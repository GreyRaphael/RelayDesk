use anyhow::Result;
use relaydesk_core::{
    HostStatus,
    config::AppConfig,
    viewer::ViewerHandle,
};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

/// Optional startup or second-instance auto-connect target supplied by desktop CLI flags
/// (`--connect-lan` / `--connect-relay` / `--pin`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoConnectRequest {
    Lan { ip: String, port: u16, pin: String },
    Relay { device_id: String },
}

/// Parse forwarded desktop CLI arguments (`nsh_core::single_instance::SecondInstance::args`)
/// into an [`AutoConnectRequest`], ignoring unknown flags and empty values safely.
pub fn parse_auto_connect_args(args: &[String]) -> Option<AutoConnectRequest> {
    let mut connect_lan: Option<String> = None;
    let mut connect_relay: Option<String> = None;
    let mut pin = String::new();

    let mut i = 0;
    while let Some(arg) = args.get(i) {
        if let Some(val) = arg.strip_prefix("--connect-lan=") {
            connect_lan = (!val.trim().is_empty()).then(|| val.trim().to_string());
        } else if arg == "--connect-lan" {
            if let Some(val) = args.get(i + 1) {
                if !val.trim().is_empty() {
                    connect_lan = Some(val.trim().to_string());
                }
                i += 1;
            }
        } else if let Some(val) = arg.strip_prefix("--connect-relay=") {
            connect_relay = (!val.trim().is_empty()).then(|| val.trim().to_string());
        } else if arg == "--connect-relay" {
            if let Some(val) = args.get(i + 1) {
                if !val.trim().is_empty() {
                    connect_relay = Some(val.trim().to_string());
                }
                i += 1;
            }
        } else if let Some(val) = arg.strip_prefix("--pin=") {
            pin = val.to_string();
        } else if arg == "--pin" {
            if let Some(val) = args.get(i + 1) {
                pin = val.clone();
                i += 1;
            }
        }
        i += 1;
    }

    if let Some(raw) = connect_lan {
        let (ip, port) = match raw.rsplit_once(':') {
            Some((h, p)) => (h.trim().to_string(), p.trim().parse::<u16>().unwrap_or(21121)),
            None => (raw, 21121),
        };
        if !ip.is_empty() {
            return Some(AutoConnectRequest::Lan { ip, port, pin });
        }
    }
    connect_relay.map(|device_id| AutoConnectRequest::Relay { device_id })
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

#[cfg(test)]
mod tests {
    use super::*;

    fn args(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn parses_second_instance_auto_connect_flags_safely() {
        assert_eq!(parse_auto_connect_args(&[]), None);
        assert_eq!(
            parse_auto_connect_args(&args(&["--unknown", "--config", "/tmp/c.json"])),
            None
        );
        assert_eq!(
            parse_auto_connect_args(&args(&["--connect-lan"])),
            None,
            "dangling flag must not panic"
        );
        assert_eq!(
            parse_auto_connect_args(&args(&["--connect-lan=", "--pin=123456"])),
            None
        );
        assert_eq!(
            parse_auto_connect_args(&args(&["--connect-lan", "192.168.1.50:22000", "--pin", "654321"])),
            Some(AutoConnectRequest::Lan {
                ip: "192.168.1.50".to_string(),
                port: 22000,
                pin: "654321".to_string(),
            })
        );
        assert_eq!(
            parse_auto_connect_args(&args(&["--pin=112233", "--connect-lan=10.0.0.9"])),
            Some(AutoConnectRequest::Lan {
                ip: "10.0.0.9".to_string(),
                port: 21121,
                pin: "112233".to_string(),
            })
        );
        assert_eq!(
            parse_auto_connect_args(&args(&["--connect-relay", "dev-abc"])),
            Some(AutoConnectRequest::Relay {
                device_id: "dev-abc".to_string(),
            })
        );
        assert_eq!(
            parse_auto_connect_args(&args(&["--connect-relay=dev-xyz"])),
            Some(AutoConnectRequest::Relay {
                device_id: "dev-xyz".to_string(),
            })
        );
    }
}
