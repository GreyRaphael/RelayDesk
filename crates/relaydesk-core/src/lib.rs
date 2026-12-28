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
use std::time::{SystemTime, UNIX_EPOCH};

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

/// Current Unix timestamp in milliseconds (returns 0 if system clock predates the epoch).
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Enqueue a control message without blocking the caller when the channel has capacity,
/// falling back to an async task (or `blocking_send` off-runtime) under transient backpressure.
pub(crate) fn send_ctrl_reliable(
    out: &tokio::sync::mpsc::Sender<relaydesk_proto::ControlMsg>,
    msg: relaydesk_proto::ControlMsg,
) {
    match out.try_send(msg) {
        Ok(()) => {}
        Err(tokio::sync::mpsc::error::TrySendError::Full(msg)) => {
            let out = out.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = out.send(msg).await;
                });
            } else {
                let _ = out.blocking_send(msg);
            }
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
    }
}

/// Install rustls's `ring` crypto provider once per process.
#[allow(deprecated)]
pub fn init_tls_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}
