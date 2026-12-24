use crate::codec::CodecPreference;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// Relay server domain or host:port, e.g. `remote.gewei.fun`.
    pub server_host: String,
    /// Use HTTPS/WSS (true in production behind Caddy 443; false for local plain HTTP testing).
    pub use_tls: bool,
    pub username: String,
    /// Saved JWT token after login.
    pub auth_token: Option<String>,
    /// Optional corporate HTTP proxy URL, e.g. `http://127.0.0.1:1080`.
    pub http_proxy: Option<String>,
    /// Stable unique ID for this machine.
    pub device_id: String,
    /// Human-readable name shown in the device list.
    pub device_name: String,
    /// Local TCP port for zero-relay LAN direct connections.
    pub direct_port: u16,
    /// Optional static token/PIN for zero-relay direct LAN connections.
    pub direct_token: Option<String>,
    /// Persisted XDG Portal restore token on Linux Wayland so the user only approves once.
    pub wayland_restore_token: Option<String>,
    pub bitrate_bps: u32,
    pub max_fps: u8,
    /// Hardware/software H.264 codec preference (defaults to `Auto`).
    #[serde(default)]
    pub codec_preference: CodecPreference,
}

impl Default for AppConfig {
    fn default() -> Self {
        let hostname = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "relaydesk-node".to_string());
        Self {
            server_host: "remote.gewei.fun".to_string(),
            use_tls: true,
            username: String::new(),
            auth_token: None,
            http_proxy: None,
            device_id: uuid::Uuid::new_v4().simple().to_string(),
            device_name: hostname,
            direct_port: 21121,
            direct_token: None,
            wayland_restore_token: None,
            bitrate_bps: 3_000_000,
            max_fps: 30,
            codec_preference: CodecPreference::Auto,
        }
    }
}

impl AppConfig {
    /// Machine-wide shared config path used by Windows Service (Session 0) so both the
    /// SYSTEM service and the desktop GUI read/write the same credentials and settings.
    pub fn shared_service_path() -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            let base = std::env::var_os("ProgramData")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
            base.join("relaydesk").join("config.json")
        }
        #[cfg(not(target_os = "windows"))]
        {
            PathBuf::from("/etc/relaydesk/config.json")
        }
    }

    pub fn default_path() -> PathBuf {
        let base = std::env::var_os("APPDATA")
            .or_else(|| std::env::var_os("XDG_CONFIG_HOME"))
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config"))
            })
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("relaydesk").join("config.json")
    }

    pub fn load_or_default(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create config dir {}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(path, json)
            .with_context(|| format!("failed to write config to {}", path.display()))?;
        Ok(())
    }
}
