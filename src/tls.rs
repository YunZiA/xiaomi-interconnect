//! Process-wide TLS provider setup for reqwest.
//!
//! reqwest 0.13 with `rustls-no-provider` requires an explicitly installed
//! rustls `CryptoProvider` before any `Client` is built. We pin the ring
//! provider so the build does not depend on cmake/nasm for aws-lc-rs.

use std::sync::Once;

static INSTALL: Once = Once::new();

/// Installs the rustls ring provider once for this process.
pub fn install_crypto_provider() {
    INSTALL.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Returns a reqwest client builder with the crypto provider already installed.
pub fn client_builder() -> reqwest::ClientBuilder {
    install_crypto_provider();
    reqwest::Client::builder()
}
