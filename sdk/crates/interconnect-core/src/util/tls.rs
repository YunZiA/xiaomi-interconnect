//! 进程共享的 TLS 加密提供器初始化。
//!
//! 启用 `rustls-no-provider` 的 reqwest 0.13 要求在构建任何 `Client` 前显式安装
//! rustls `CryptoProvider`；此处固定使用 ring 提供器，避免构建依赖 aws-lc-rs 的 cmake/nasm。

use std::sync::Once;

static INSTALL: Once = Once::new();

/// 为当前进程一次性安装 rustls ring 加密提供器。
pub fn install_crypto_provider() {
    INSTALL.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// 返回已完成加密提供器安装的 reqwest 客户端构建器。
pub fn client_builder() -> reqwest::ClientBuilder {
    install_crypto_provider();
    reqwest::Client::builder()
}
