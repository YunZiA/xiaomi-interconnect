//! 小米入站服务模块；将线协议兼容状态机与引导配置、身份信任、路由、物理 I/O 及诊断记录解耦。
mod authentication;
mod cli;
mod connected;
mod constants;
mod diagnostics;
mod identity;
mod physical;
mod protocol;
mod routes;
mod server;
mod session;

pub use cli::InboundServiceOptions;

/// 在调用线程上运行入站服务（由运行时工作线程托管，事件与指令均走进程内通道）。
pub fn run_service(options: InboundServiceOptions) -> anyhow::Result<()> {
    server::run(options)
}

