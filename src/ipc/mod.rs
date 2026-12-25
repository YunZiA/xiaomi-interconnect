//! 进程间通信（IPC）基础设施：跨平台本地传输层、长度前缀帧编解码、强类型协议与服务端/客户端。
//!
//! 本模块仅承担进程边界的强类型通信与事件同步，不依赖界面框架或默认目录探测。

pub(crate) mod client;
pub(crate) mod framing;
mod observation;
pub(crate) mod protocol;
pub(crate) mod server;
pub(crate) mod transport;

pub(crate) use client::IpcClient;
#[allow(unused_imports)]
pub(crate) use server::IpcServer;

#[cfg(test)]
mod tests;
