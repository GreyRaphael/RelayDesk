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

/// Strictly parse a user-supplied LAN address (`host`, `host:port`, `[ipv6]:port`, `[ipv6]`,
/// or bare IPv6 like `::1`) into `(connect_host, port)`. IPv6 hosts are returned bracketed so
/// `format!("{host}:{port}")` always produces a valid socket address.
pub fn parse_host_port(raw: &str, default_port: u16) -> std::result::Result<(String, u16), &'static str> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("empty address");
    }
    if s.contains("://") || s.chars().any(char::is_whitespace) {
        return Err("invalid address format");
    }

    if let Some(rest) = s.strip_prefix('[') {
        let (inside, tail) = rest.split_once(']').ok_or("unclosed IPv6 bracket")?;
        if inside.parse::<std::net::Ipv6Addr>().is_err() {
            return Err("invalid IPv6 address");
        }
        let port = if tail.is_empty() {
            default_port
        } else if let Some(p_str) = tail.strip_prefix(':') {
            parse_nonzero_port(p_str)?
        } else {
            return Err("invalid characters after IPv6 bracket");
        };
        return Ok((format!("[{inside}]"), port));
    }

    if s.parse::<std::net::Ipv6Addr>().is_ok() {
        return Ok((format!("[{s}]"), default_port));
    }

    if let Some((host, port_str)) = s.split_once(':') {
        if port_str.contains(':') {
            return Err("invalid IPv6 address (wrap IPv6 with port in brackets)");
        }
        let host = host.trim();
        if host.is_empty() {
            return Err("empty host");
        }
        let port = parse_nonzero_port(port_str)?;
        return Ok((host.to_string(), port));
    }

    Ok((s.to_string(), default_port))
}

fn parse_nonzero_port(raw: &str) -> std::result::Result<u16, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid port number");
    }
    let port = trimmed.parse::<u16>().map_err(|_| "port out of range (1-65535)")?;
    if port == 0 {
        return Err("port must be 1-65535");
    }
    Ok(port)
}

/// Parse forwarded desktop CLI arguments (`nsh_core::single_instance::SecondInstance::args`)
/// into an [`AutoConnectRequest`], ignoring unknown flags, dangling flags, and invalid values safely.
pub fn parse_auto_connect_args(args: &[String]) -> Option<AutoConnectRequest> {
    let mut connect_lan: Option<String> = None;
    let mut connect_relay: Option<String> = None;
    let mut pin = String::new();

    let mut i = 0;
    while let Some(arg) = args.get(i) {
        if let Some(val) = arg.strip_prefix("--connect-lan=") {
            connect_lan = (!val.trim().is_empty()).then(|| val.trim().to_string());
        } else if arg == "--connect-lan" {
            if let Some(val) = args.get(i + 1).filter(|v| !v.starts_with("--")) {
                if !val.trim().is_empty() {
                    connect_lan = Some(val.trim().to_string());
                }
                i += 1;
            }
        } else if let Some(val) = arg.strip_prefix("--connect-relay=") {
            connect_relay = (!val.trim().is_empty()).then(|| val.trim().to_string());
        } else if arg == "--connect-relay" {
            if let Some(val) = args.get(i + 1).filter(|v| !v.starts_with("--")) {
                if !val.trim().is_empty() {
                    connect_relay = Some(val.trim().to_string());
                }
                i += 1;
            }
        } else if let Some(val) = arg.strip_prefix("--pin=") {
            pin = val.to_string();
        } else if arg == "--pin" {
            if let Some(val) = args.get(i + 1).filter(|v| !v.starts_with("--")) {
                pin = val.clone();
                i += 1;
            }
        }
        i += 1;
    }

    if let Some(raw) = connect_lan {
        if let Ok((ip, port)) = parse_host_port(&raw, 21121) {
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

    /// Return the latest persisted Wayland Portal `restore_token` captured by the host backend,
    /// if any, so GUI config saves never overwrite it with stale startup state.
    fn latest_wayland_restore_token(&self) -> Option<String> {
        None
    }

    /// Combined snapshot used by the periodic desktop poll: `(host_status, service_running, service_config_path)`.
    fn poll_host_state(&self) -> (HostStatus, bool, Option<PathBuf>) {
        let svc_cfg = self.running_windows_service_config_path();
        let svc_running = svc_cfg.is_some() || self.is_windows_service_running();
        (self.host_status(), svc_running, svc_cfg)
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
        // Adjacent `--flag` tokens must not be swallowed as flag values.
        assert_eq!(
            parse_auto_connect_args(&args(&["--connect-lan", "--pin", "1234"])),
            None
        );
        assert_eq!(
            parse_auto_connect_args(&args(&["--pin", "--connect-lan", "10.0.0.9"])),
            Some(AutoConnectRequest::Lan {
                ip: "10.0.0.9".to_string(),
                port: 21121,
                pin: String::new(),
            })
        );
        assert_eq!(
            parse_auto_connect_args(&args(&["--connect-relay", "--connect-lan", "10.0.0.9"])),
            Some(AutoConnectRequest::Lan {
                ip: "10.0.0.9".to_string(),
                port: 21121,
                pin: String::new(),
            })
        );
        // Invalid port is rejected instead of silently defaulting to 21121.
        assert_eq!(
            parse_auto_connect_args(&args(&["--connect-lan=10.0.0.9:abc"])),
            None
        );
        assert_eq!(
            parse_auto_connect_args(&args(&["--connect-lan=[::1]:22000", "--pin=99"])),
            Some(AutoConnectRequest::Lan {
                ip: "[::1]".to_string(),
                port: 22000,
                pin: "99".to_string(),
            })
        );
    }

    #[test]
    fn parses_host_port_strictly_with_ipv6_support() {
        assert_eq!(parse_host_port("192.168.1.50", 21121), Ok(("192.168.1.50".into(), 21121)));
        assert_eq!(parse_host_port("192.168.1.50:22000", 21121), Ok(("192.168.1.50".into(), 22000)));
        assert_eq!(parse_host_port("::1", 21121), Ok(("[::1]".into(), 21121)));
        assert_eq!(parse_host_port("[::1]", 21121), Ok(("[::1]".into(), 21121)));
        assert_eq!(parse_host_port("[::1]:22000", 21121), Ok(("[::1]".into(), 22000)));
        assert_eq!(parse_host_port("2001:db8::1", 21121), Ok(("[2001:db8::1]".into(), 21121)));
        for bad in [
            "",
            "   ",
            "192.168.1.50:",
            "192.168.1.50:0",
            "192.168.1.50:abc",
            "192.168.1.50:99999",
            "[::1",
            "[::1]:0",
            "2001:db8::1:21121",
            "http://192.168.1.50:21121",
            ":21121",
        ] {
            assert!(parse_host_port(bad, 21121).is_err(), "expected error for {bad:?}");
        }
    }
}
