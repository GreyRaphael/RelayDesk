use crate::codec::CodecPreference;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_SAVED_DEVICES: usize = 50;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiLanguage {
    #[default]
    Zh,
    En,
}

impl UiLanguage {
    pub const fn toggle(self) -> Self {
        match self {
            Self::Zh => Self::En,
            Self::En => Self::Zh,
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Zh => "中文",
            Self::En => "EN",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SavedDeviceKind {
    Relay {
        device_id: String,
    },
    DirectLan {
        ip: String,
        port: u16,
        pin: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedDevice {
    /// Stable deduplication key (`relay:<device_id>` or `lan:<ip>:<port>`).
    pub key: String,
    pub name: String,
    #[serde(default)]
    pub alias: Option<String>,
    #[serde(default)]
    pub os: String,
    pub kind: SavedDeviceKind,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub last_connected_unix: u64,
}

impl SavedDevice {
    pub fn display_name(&self) -> &str {
        self.alias
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.name)
    }

    pub fn matches_query(&self, query: &str) -> bool {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return true;
        }
        if self.name.to_ascii_lowercase().contains(&q)
            || self.os.to_ascii_lowercase().contains(&q)
            || self
                .alias
                .as_deref()
                .is_some_and(|a| a.to_ascii_lowercase().contains(&q))
        {
            return true;
        }
        match &self.kind {
            SavedDeviceKind::Relay { device_id } => device_id.to_ascii_lowercase().contains(&q),
            SavedDeviceKind::DirectLan { ip, port, .. } => {
                format!("{ip}:{port}").to_ascii_lowercase().contains(&q)
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// Relay server domain or host:port, e.g. `remote.gewei.fun` or `remote.gewei.fun:8443`.
    pub server_host: String,
    /// Use HTTPS/WSS (true in production behind Caddy; false for local plain HTTP testing).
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
    /// Keep RelayDesk running in the system tray when closing the main window.
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,
    /// Recent and favorite remote connections persisted locally.
    #[serde(default)]
    pub saved_devices: Vec<SavedDevice>,
    /// UI dark mode preference (false = Light, true = Dark).
    #[serde(default)]
    pub dark_mode: bool,
    /// UI display language (`zh` or `en`).
    #[serde(default)]
    pub language: UiLanguage,
    /// Black out the host's local monitor(s) while a remote viewer is connected (without locking).
    #[serde(default)]
    pub privacy_blackout: bool,
    /// Automatically plug in a Windows virtual display when no physical monitor is detected.
    #[serde(default)]
    pub virtual_display: bool,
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
            minimize_to_tray: true,
            saved_devices: Vec::new(),
            dark_mode: false,
            language: UiLanguage::Zh,
            privacy_blackout: false,
            virtual_display: false,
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
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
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

    /// Upsert a recent connection record (preserving existing favorite status and alias).
    pub fn record_connection(&mut self, key: String, name: String, os: String, kind: SavedDeviceKind) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Some(existing) = self.saved_devices.iter_mut().find(|d| d.key == key) {
            if !name.is_empty() {
                existing.name = name;
            }
            if !os.is_empty() {
                existing.os = os;
            }
            existing.kind = kind;
            existing.last_connected_unix = now;
        } else {
            self.saved_devices.push(SavedDevice {
                key,
                name,
                alias: None,
                os,
                kind,
                favorite: false,
                last_connected_unix: now,
            });
        }
        self.sort_and_trim_saved_devices();
    }

    pub fn toggle_favorite(&mut self, key: &str) -> bool {
        let mut new_state = false;
        if let Some(dev) = self.saved_devices.iter_mut().find(|d| d.key == key) {
            dev.favorite = !dev.favorite;
            new_state = dev.favorite;
        }
        self.sort_and_trim_saved_devices();
        new_state
    }

    pub fn remove_saved_device(&mut self, key: &str) {
        self.saved_devices.retain(|d| d.key != key);
    }

    fn sort_and_trim_saved_devices(&mut self) {
        self.saved_devices.sort_by(|a, b| {
            b.favorite
                .cmp(&a.favorite)
                .then_with(|| b.last_connected_unix.cmp(&a.last_connected_unix))
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        });
        if self.saved_devices.len() > MAX_SAVED_DEVICES {
            self.saved_devices.truncate(MAX_SAVED_DEVICES);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_devices_upsert_favorite_sort_and_filter() {
        let mut cfg = AppConfig::default();
        cfg.record_connection(
            "relay:dev-1".into(),
            "Office Win10".into(),
            "windows".into(),
            SavedDeviceKind::Relay {
                device_id: "dev-1".into(),
            },
        );
        cfg.record_connection(
            "lan:192.168.1.50:21121".into(),
            "Lab Linux".into(),
            "linux".into(),
            SavedDeviceKind::DirectLan {
                ip: "192.168.1.50".into(),
                port: 21121,
                pin: "1234".into(),
            },
        );
        assert_eq!(cfg.saved_devices.len(), 2);

        // Favoriting Office Win10 pins it to the top and survives subsequent reconnect upserts.
        assert!(cfg.toggle_favorite("relay:dev-1"));
        assert_eq!(cfg.saved_devices[0].key, "relay:dev-1");
        cfg.record_connection(
            "relay:dev-1".into(),
            "Office Win10 Pro".into(),
            "windows".into(),
            SavedDeviceKind::Relay {
                device_id: "dev-1".into(),
            },
        );
        assert!(cfg.saved_devices[0].favorite);
        assert_eq!(cfg.saved_devices[0].name, "Office Win10 Pro");

        assert!(cfg.saved_devices[1].matches_query("192.168.1.50"));
        assert!(!cfg.saved_devices[1].matches_query("nonexistent"));

        // JSON roundtrip preserves defaults and saved devices.
        cfg.dark_mode = true;
        cfg.language = UiLanguage::En;
        let json = serde_json::to_string(&cfg).unwrap();
        let parsed: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.saved_devices, cfg.saved_devices);
        assert!(parsed.minimize_to_tray);
        assert!(parsed.dark_mode);
        assert_eq!(parsed.language, UiLanguage::En);

        // Older config JSON without `dark_mode`/`language` deserializes with sane defaults.
        let legacy: AppConfig = serde_json::from_str(
            r#"{"server_host":"remote.gewei.fun","use_tls":true,"username":"","auth_token":null,"http_proxy":null,"device_id":"id1","device_name":"PC","direct_port":21121,"direct_token":null,"wayland_restore_token":null,"bitrate_bps":3000000,"max_fps":30}"#,
        )
        .unwrap();
        assert!(!legacy.dark_mode);
        assert_eq!(legacy.language, UiLanguage::Zh);

        cfg.remove_saved_device("lan:192.168.1.50:21121");
        assert_eq!(cfg.saved_devices.len(), 1);
    }
}
