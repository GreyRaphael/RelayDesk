pub mod capture;
pub mod clipboard;
pub mod codec;
pub mod config;
pub mod file_transfer;
pub mod host;
pub mod input;
pub mod platform;
pub mod service_ipc;
pub mod terminal;
pub mod transport;
pub mod tunnel;
pub mod viewer;

use std::sync::Once;

/// Install rustls's `ring` crypto provider once per process.
#[allow(deprecated)]
pub fn init_tls_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}
