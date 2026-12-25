//! 单线程 `Slab` 容器使用的语义索引类型别名。

/// `Slab<Task>` 中的任务索引
pub type TaskIndex = usize;

/// `Slab<Task>` 中的任务标识（与 [`TaskIndex`] 等价）
pub type TaskId = TaskIndex;

/// `Slab<WriteHandle>` 中的集中写入句柄索引
pub type HandleIndex = usize;

/// 单任务下分段连接索引
pub type ConnectIndex = usize;
