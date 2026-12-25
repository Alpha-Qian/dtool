//! 下载应用外部观测钩子接口（如非致命错误记录）。

use std::collections::VecDeque;

/// 内部出现非致命异常（如嗅探回退、单段重试）时回调的钩子接口。
pub trait ErrorHook<E> {
    fn record_inner_error(&mut self, error: E);
}

/// 空操作错误钩子（忽略所有内部非致命错误）。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopErrorHook;

impl<E> ErrorHook<E> for NoopErrorHook {
    fn record_inner_error(&mut self, _error: E) {}
}

/// 基于 `VecDeque` 的内存错误日志收集器，便于监控与测试断言。
#[derive(Debug, Clone)]
pub struct ErrorLog<E>(pub VecDeque<E>);

impl<E> Default for ErrorLog<E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<E> ErrorLog<E> {
    /// 创建空的错误日志队列。
    pub fn new() -> Self {
        Self(VecDeque::new())
    }

    /// 已记录的错误条数。
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// 只读遍历已记录错误。
    pub fn iter(&self) -> std::collections::vec_deque::Iter<'_, E> {
        self.0.iter()
    }

    /// 取出全部错误。
    pub fn drain(&mut self) -> std::collections::vec_deque::Drain<'_, E> {
        self.0.drain(..)
    }

    /// 消费自身取出底层队列。
    pub fn into_inner(self) -> VecDeque<E> {
        self.0
    }
}

impl<E> ErrorHook<E> for ErrorLog<E> {
    fn record_inner_error(&mut self, error: E) {
        self.0.push_back(error);
    }
}

/// 单次下载任务的实时进度快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadProgress {
    /// 当前任务累计已提交写入的字节数（含断点续传起始偏移）
    pub downloaded_bytes: u64,
    /// 文件已知总字节数（`chunked` 或无 `Content-Length` 流模式下为 `None`）
    pub total_bytes: Option<u64>,
    /// 当前活跃的分段连接数
    pub active_connections: usize,
}

/// 单线程下载实时进度观测回调接口。
pub trait ProgressHook {
    fn on_progress(&mut self, progress: DownloadProgress);
}

/// 空操作进度钩子（忽略所有进度回调）。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopProgressHook;

impl ProgressHook for NoopProgressHook {
    fn on_progress(&mut self, _progress: DownloadProgress) {}
}

impl<F: FnMut(DownloadProgress)> ProgressHook for F {
    fn on_progress(&mut self, progress: DownloadProgress) {
        self(progress);
    }
}

/// 零分配栈借用错误钩子适配器（避免与外部闭包或引用实现冲突）。
pub(crate) struct MutErrorHook<'a, E>(pub(crate) &'a mut E);

impl<Err, E: ErrorHook<Err>> ErrorHook<Err> for MutErrorHook<'_, E> {
    fn record_inner_error(&mut self, error: Err) {
        self.0.record_inner_error(error);
    }
}

/// 零分配栈借用进度钩子适配器（避免与 `impl<F: FnMut(DownloadProgress)> ProgressHook for F` 冲突）。
pub(crate) struct MutProgressHook<'a, P>(pub(crate) &'a mut P);

impl<P: ProgressHook> ProgressHook for MutProgressHook<'_, P> {
    fn on_progress(&mut self, progress: DownloadProgress) {
        self.0.on_progress(progress);
    }
}
