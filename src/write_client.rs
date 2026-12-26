//! 集中式异步向量化磁盘写入子系统。

pub(crate) mod handle_client;
#[cfg(windows)]
pub(crate) mod windows_gather;
pub(crate) mod write_executer;
