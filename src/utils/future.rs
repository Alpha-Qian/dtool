//! 静态分发 `Future` 枚举与零 `spawn` 组合器工具。
//!
//! 提供不依赖 `dyn Future`、不依赖堆装箱的静态分发原语，用于在单线程完成式异步模型中
//! 组合异构 `Future` 与构造同构 `Future` 迭代器。

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

/// 将两个不同类型的 `Future` 收敛为静态分发枚举（替代 `Pin<Box<dyn Future>>`）。
///
/// 典型用途：将集中式写入执行协程与下载任务协程放入同一个 `Iterator` 或
/// `FuturesUnordered` 中并发驱动，全程零堆分配与零动态分发。
pub enum EitherFuture<F1, F2> {
    /// 第一类 `Future` 分支（例如集中式写入执行协程）
    First(F1),
    /// 第二类 `Future` 分支（例如单个下载任务协程）
    Second(F2),
}

/// [`EitherFuture`] 对应的静态分发输出枚举。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EitherOutput<O1, O2> {
    /// 来自 [`EitherFuture::First`] 的输出
    First(O1),
    /// 来自 [`EitherFuture::Second`] 的输出
    Second(O2),
}

impl<F1, F2> Future for EitherFuture<F1, F2>
where
    F1: Future,
    F2: Future,
{
    type Output = EitherOutput<F1::Output, F2::Output>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: 结构化 Pin 投影保证：
        // 1. `EitherFuture` 未实现 `Drop`，不会在析构前移动内部字段；
        // 2. 此处仅就地匹配枚举变体并构造对应字段的 `Pin<&mut _>`，绝不替换变体或移出内部 `Future`；
        // 3. `EitherFuture` 仅在 `F1: Unpin && F2: Unpin` 时自动实现 `Unpin`。
        unsafe {
            match self.get_unchecked_mut() {
                EitherFuture::First(f1) => Pin::new_unchecked(f1).poll(cx).map(EitherOutput::First),
                EitherFuture::Second(f2) => {
                    Pin::new_unchecked(f2).poll(cx).map(EitherOutput::Second)
                }
            }
        }
    }
}

/// 单副本并发驱动后台伴随 `Future`（如写入执行协程）与主任务 `Future` 的静态状态机组合器。
///
/// 相比 `async fn` 嵌套 `futures::future::join` + 内部 `async` 块，仅存储一份 `B` 与一份 `F`
/// 以减小协程帧体积；当 `task` 完成或该组合 `Future` 被外部取消 Drop 时，保证至多调用一次 `on_done`
/// （例如通知后台协程刷盘退出），随后等待 `background` 正常收尾再返回 `task` 的输出。
pub struct JoinWithCleanup<B, F: Future, C: FnMut()> {
    background: Option<B>,
    task: Option<F>,
    output: Option<F::Output>,
    on_done: C,
    cleanup_called: bool,
}

impl<B, F, C> JoinWithCleanup<B, F, C>
where
    B: Future<Output = ()>,
    F: Future,
    C: FnMut(),
{
    /// 构造一个并发驱动 `background` 与 `task`、并在 `task` 结束或取消时执行 `on_done` 的组合 `Future`。
    pub fn new(background: B, task: F, on_done: C) -> Self {
        Self {
            background: Some(background),
            task: Some(task),
            output: None,
            on_done,
            cleanup_called: false,
        }
    }
}

impl<B, F, C> Future for JoinWithCleanup<B, F, C>
where
    B: Future<Output = ()>,
    F: Future,
    C: FnMut(),
{
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: 结构化 Pin 投影：
        // 1. `background` 与 `task` 仅就地 `poll` 或在完成后置为 `None` 原位析构，永不移动；
        // 2. `Drop` 实现仅读取 `cleanup_called` 并调用 `on_done`，不移动任何内部 `Future`。
        let this = unsafe { self.get_unchecked_mut() };

        if let Some(task) = this.task.as_mut() {
            // SAFETY: `this.task` 处于 pinned 内存位置，不会再被移动。
            if let Poll::Ready(out) = unsafe { Pin::new_unchecked(task) }.poll(cx) {
                this.output = Some(out);
                this.task = None;
                if !this.cleanup_called {
                    this.cleanup_called = true;
                    (this.on_done)();
                }
            }
        }

        if let Some(bg) = this.background.as_mut() {
            // SAFETY: `this.background` 处于 pinned 内存位置，不会再被移动。
            if unsafe { Pin::new_unchecked(bg) }.poll(cx).is_ready() {
                this.background = None;
            }
        }

        if this.task.is_none() && this.background.is_none() {
            Poll::Ready(this.output.take().expect("任务完成后必存在输出"))
        } else {
            Poll::Pending
        }
    }
}

impl<B, F: Future, C: FnMut()> Drop for JoinWithCleanup<B, F, C> {
    fn drop(&mut self) {
        if !self.cleanup_called {
            self.cleanup_called = true;
            (self.on_done)();
        }
    }
}

/// 在单线程完成式异步执行器中主动让出一次轮询机会，
/// 避免同步就绪的 IOCP / 回环 I/O 连续霸占主线程饿死集中写入或协议消费协程。
pub(crate) async fn yield_now() {
    let mut yielded = false;
    std::future::poll_fn(|cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await;
}

/// 将一个首项 `Future` 与一组同类型 `Future` 合并为静态分发的同构迭代器
/// （元素类型为 [`EitherFuture`]，零 `dyn Future`、零 `spawn`）。
pub fn merge_either_futures<F1, F2, I>(
    first: F1,
    seconds: I,
) -> impl Iterator<Item = EitherFuture<F1, F2>>
where
    F1: Future,
    F2: Future,
    I: IntoIterator<Item = F2>,
{
    std::iter::once(EitherFuture::First(first)).chain(seconds.into_iter().map(EitherFuture::Second))
}

/// 将集中式写入执行协程 `Future` 与一组同类型下载任务 `Future` 合并为静态分发的同构迭代器
/// （元素类型为 [`EitherFuture`]，零 `dyn Future`、零 `spawn`）。
///
/// 迭代器首项为 [`EitherFuture::First`]（写入执行协程），后续各项为 [`EitherFuture::Second`]（下载任务）。
/// 调用方可直接将其收集进 `FuturesUnordered` 或交给自定义执行器驱动，并在所有下载任务结束后通知写入协程退出。
pub fn merge_writer_and_futures<W, F, I>(
    writer_fut: W,
    futures: I,
) -> impl Iterator<Item = EitherFuture<W, F>>
where
    W: Future<Output = ()>,
    F: Future,
    I: IntoIterator<Item = F>,
{
    merge_either_futures(writer_fut, futures)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::pin::pin;
    use std::task::Waker;

    use futures::stream::{FuturesUnordered, StreamExt};

    #[test]
    fn either_future_and_merge_iterator_drive_heterogeneous_futures_without_dyn() {
        async fn label(s: &'static str) -> &'static str {
            s
        }

        futures::executor::block_on(async {
            let writer_like = async { 10u32 };
            let downloads = [label("a"), label("b")];

            let mut futs: FuturesUnordered<_> =
                merge_either_futures(writer_like, downloads).collect();

            let mut first_val = None;
            let mut second_vals = Vec::new();
            while let Some(out) = futs.next().await {
                match out {
                    EitherOutput::First(v) => first_val = Some(v),
                    EitherOutput::Second(s) => second_vals.push(s),
                }
            }
            second_vals.sort_unstable();
            assert_eq!(first_val, Some(10));
            assert_eq!(second_vals, vec!["a", "b"]);
        });
    }

    #[test]
    fn join_with_cleanup_invokes_on_done_once_on_completion_and_on_cancel() {
        // 1. 正常完成路径：task 完成后触发 on_done，随后 background 退出并返回 task 输出
        let cleaned = Cell::new(0usize);
        let out = futures::executor::block_on(JoinWithCleanup::new(
            std::future::poll_fn(|_| {
                if cleaned.get() > 0 {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }),
            async { 42u32 },
            || cleaned.set(cleaned.get() + 1),
        ));
        assert_eq!(out, 42);
        assert_eq!(cleaned.get(), 1);

        // 2. 提前取消 Drop 路径：未完成即 Drop 也必须触发一次 on_done
        let cancelled = Cell::new(0usize);
        {
            let mut fut = pin!(JoinWithCleanup::new(
                std::future::pending::<()>(),
                std::future::pending::<u32>(),
                || cancelled.set(cancelled.get() + 1),
            ));
            let waker = Waker::noop();
            let mut cx = Context::from_waker(waker);
            assert!(fut.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(cancelled.get(), 1);
    }
}
