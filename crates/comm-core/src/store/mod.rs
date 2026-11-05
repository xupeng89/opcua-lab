//! 点位存储模块入口。
//!
//! 当前只有内存实现 [`memory::PointStore`]；公开路径 `comm_core::store::PointStore` 保持不变。

mod memory;

pub use memory::PointStore;
