// GUI 应用：Windows 下不创建控制台窗口（测试二进制保留控制台以便看输出）。
#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]

//! 小米互联互通（Xiaomi Interconnect）——单进程、单二进制桌面客户端。

// 部分协议保真模块转录了 UI 路径暂未消费的小米线协议词汇（帧类型、操作码表、BLE 常量、
// 端点枚举等）并刻意关闭 `dead_code` 检查；其余模块须保持无死码告警，以便及时捕获新增冗余代码。

mod application_api;
pub(crate) mod application_events;
mod bluetooth;
mod bootstrap;
mod continuity;
mod gpui_app;
mod host;
mod paths;
mod platform;
mod runtime;
mod service_api;
mod services;
mod tls;

fn main() {
    gpui_app::run_main(bootstrap::start);
}
