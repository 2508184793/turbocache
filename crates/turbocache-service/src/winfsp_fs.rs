//! WinFsp 透明文件系统加速层门面（具体实现已模块化拆分为 `winfsp/{ffi, cross_session, slots, mod}.rs`）

#[cfg(windows)]
pub use crate::winfsp::{try_init_winfsp, VirtualFileSpaceBackend, WinFspMountHandle};
