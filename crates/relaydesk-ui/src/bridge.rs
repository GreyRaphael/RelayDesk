use anyhow::Result;
use relaydesk_core::{
    config::AppConfig,
    host::HostStatus,
    viewer::ViewerHandle,
};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

/// Optional startup auto-connect target supplied by desktop CLI flags (`--connect-lan` / `--connect-relay`).
#[derive(Debug, Clone)]
pub enum AutoConnectRequest {
    Lan { ip: String, port: u16, pin: String },
    Relay { device_id: String },
}

/// Platform capability bridge separating cross-platform NSH UI (`relaydesk-ui`) from
/// desktop-only OS integrations (host screen capture engine, Windows Service, Windows VDD,
/// Windows `WH_KEYBOARD_LL` system key grabber, and CLI startup options).
///
/// On Android (and in headless tests), the default [`ViewerOnlyBridge`] is used:
/// `is_host_capable()` is `false`, so all host/service/VDD controls remain hidden.
pub trait PlatformBridge: Send + Sync + 'static {
    fn is_host_capable(&self) -> bool {
        false
    }

    fn initial_config_path(&self) -> PathBuf {
        AppConfig::default_path()
    }

    fn initial_auto_connect(&self) -> Option<AutoConnectRequest> {
        None
    }

    fn start_host(&self, _cfg: &AppConfig) -> Result<()> {
        anyhow::bail!("host mode is not supported on this platform")
    }

    fn stop_host(&self) {}

    fn host_status(&self) -> HostStatus {
        HostStatus::Stopped
    }

    fn supports_key_grab(&self) -> bool {
        false
    }

    fn set_key_grab(&self, _handle: Option<ViewerHandle>) {}

    fn supports_windows_service(&self) -> bool {
        false
    }

    fn is_windows_service_running(&self) -> bool {
        false
    }

    fn running_windows_service_config_path(&self) -> Option<PathBuf> {
        None
    }

    fn reload_windows_service(&self) -> Result<()> {
        Ok(())
    }

    fn launch_windows_service_uac(&self, _flag: &str) -> Result<()> {
        anyhow::bail!("Windows Service is only supported on Windows")
    }

    fn supports_windows_vdd(&self) -> bool {
        false
    }

    fn is_windows_vdd_installed(&self) -> bool {
        false
    }

    fn active_windows_vdd_count(&self) -> usize {
        0
    }

    fn launch_windows_vdd_uac(&self, _flag: &str) -> Result<()> {
        anyhow::bail!("Windows Virtual Display is only supported on Windows")
    }

    fn plug_windows_vdd(&self, _plug_in: bool) -> Result<()> {
        anyhow::bail!("Windows Virtual Display is only supported on Windows")
    }
}

/// Default mobile / viewer-only bridge used on Android and headless UI tests.
pub struct ViewerOnlyBridge;

impl PlatformBridge for ViewerOnlyBridge {}

static BRIDGE: OnceLock<Arc<dyn PlatformBridge>> = OnceLock::new();

/// Register the desktop platform bridge before starting the NSH application.
pub fn register_platform_bridge(bridge: Arc<dyn PlatformBridge>) {
    let _ = BRIDGE.set(bridge);
}

/// Access the active platform bridge (defaults to [`ViewerOnlyBridge`] if none registered).
pub fn platform_bridge() -> Arc<dyn PlatformBridge> {
    BRIDGE
        .get()
        .cloned()
        .unwrap_or_else(|| Arc::new(ViewerOnlyBridge))
}
