//! Windows 虚拟远程文件系统（Dokan 2）。
//!
//! 该模块直接消费统一的 `remote_file::backend::RemoteFsBackend` 数据面，
//! 将 Dokan 2 ABI 回调、句柄生命周期和盘符管理与底层 SMB2 传输解耦。

pub mod dokan;
pub mod handles;
pub mod mount;

#[cfg(target_os = "windows")]
pub(crate) use mount::{DriveMountState, VirtualDriveManager};
