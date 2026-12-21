// GUI 应用：Windows 下不创建控制台窗口（测试二进制保留控制台以便看输出）。
#![cfg_attr(all(target_os = "windows", not(test)), windows_subsystem = "windows")]

//! Xiaomi Interconnect — one process, one binary.

// Protocol-fidelity modules below transcribe Xiaomi wire vocabulary (frame
// types, opcode tables, BLE constants, endpoint enums) that the UI path does
// not consume yet. They keep `dead_code` off deliberately; every other module
// must stay lint-clean so new dead code is caught immediately.

mod bluetooth;
mod continuity;
mod gpui_app;
mod host;
mod paths;
mod platform;
mod runtime;
mod service_api;
mod services;
mod tls;
mod transport;

fn main() {
    gpui_app::run_main();
}
