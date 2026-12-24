//! 小米云服务 (`MiCloud`) 与 Passport 账号认证服务。
//!
//! 原先位于桌面界面层 `gpui_app/backend/`，现收敛至独立业务服务层 `services/micloud/`，
//! 与 GPUI 表现层彻底解耦，便于云通知、身份引导与桌面前端复用。

pub mod client;
pub mod passport;
pub mod qr_login;

pub use self::client::*;
pub use self::passport::*;
pub use self::qr_login::*;
