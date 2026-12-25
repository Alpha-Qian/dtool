//! 通用基础工具子系统。
//!
//! 集中存放与具体业务解耦的底层基础设施：
//! - [`future`]：静态分发 `Future` 枚举（[`EitherFuture`] / [`EitherOutput`]）、
//!   带收尾清理的单副本并发驱动器（[`JoinWithCleanup`]）及同构 `Future` 迭代器合并工具；
//! - [`type_alias`]：单线程 `Slab` 容器语义索引别名（[`TaskIndex`]、[`TaskId`]、[`HandleIndex`]、[`ConnectIndex`]）。

pub mod future;
pub mod type_alias;

pub use future::{
    EitherFuture, EitherOutput, JoinWithCleanup, merge_either_futures, merge_writer_and_futures,
};
pub use type_alias::{ConnectIndex, HandleIndex, TaskId, TaskIndex};
