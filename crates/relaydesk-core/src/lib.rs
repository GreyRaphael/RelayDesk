#[cfg(feature = "host")]
pub mod capture;
pub mod clipboard;
pub mod codec;
pub mod config;
pub mod file_transfer;
#[cfg(feature = "host")]
pub mod host;
#[cfg(feature = "host")]
pub mod input;
#[cfg(feature = "host")]
pub mod platform;
#[cfg(feature = "host")]
pub mod service_ipc;
#[cfg(feature = "host")]
pub mod terminal;
pub mod transport;
pub mod tunnel;
pub mod viewer;

use std::sync::Once;

/// Host runtime status shared with cross-platform UI even on viewer-only builds (Android).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostStatus {
    Stopped,
    Running {
        direct_port: u16,
        relay_connected: bool,
        active_sessions: usize,
    },
}

/// Install rustls's `ring` crypto provider once per process.
#[allow(deprecated)]
pub fn init_tls_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}
