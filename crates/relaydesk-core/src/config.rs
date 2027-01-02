use crate::codec::{CodecPreference, HostEncodeMode, VideoCodecPreference};
use crate::viewer::QualityPreset;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_SAVED_DEVICES: usize = 50;
const CONFIG_FILE_NAME: &str = "config.json";
static WRITE_PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

fn default_true() -> bool {
    true
}

fn default_log_level() -> String {
    LogLevel::Info.as_str().to_string()
}

/// Preset application log levels (persisted as lowercase strings in `config.json` so hand-edited
/// uppercase values or custom `RUST_LOG` filter expressions continue loading cleanly).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogLevel {
    Off,
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    pub const ALL: [Self; 6] = [
        Self::Off,
        Self::Error,
        Self::Warn,
        Self::Info,
        Self::Debug,
        Self::Trace,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "error" => Some(Self::Error),
            "warn" => Some(Self::Warn),
            "info" => Some(Self::Info),
            "debug" => Some(Self::Debug),
            "trace" => Some(Self::Trace),
            _ => None,
        }
    }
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
    /// Relay server domain or host:port, e.g. `relay.example.com` or `relay.example.com:8443`.
    pub server_host: String,
    /// Use HTTPS/WSS (true in production behind Caddy; false for local plain HTTP testing).
    pub use_tls: bool,
    pub username: String,
    /// Saved JWT token after login.
    pub auth_token: Option<String>,
    /// Optional corporate HTTP proxy URL, e.g. `http://127.0.0.1:1080`.
    pub http_proxy: Option<String>,
    /// Optional TLS SNI hostname override (like `wstunnel --tls-sni-override www.microsoft.com`).
    /// When set without `tls_cert_sha256`, CA/hostname verification is skipped automatically.
    #[serde(default)]
    pub tls_sni_override: Option<String>,
    /// Optional server certificate SHA-256 fingerprint pin (64 hex chars, colons allowed).
    /// Advanced config.json-only override: validates the exact server cert fingerprint instead of
    /// public CA roots or SNI auto-skip.
    #[serde(default)]
    pub tls_cert_sha256: Option<String>,
    /// Skip TLS CA/hostname verification (for self-signed certs without SNI override).
    #[serde(default)]
    pub tls_insecure_skip_verify: bool,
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
    /// Host-side screen encoding mode (desktop hosts only).
    #[serde(default)]
    pub host_encode_mode: HostEncodeMode,
    /// Viewer-side preferred video codec format (`Auto` = prefer H.265, or `H264Only`).
    #[serde(default)]
    pub viewer_video_codec: VideoCodecPreference,
    /// Viewer-side hardware/software decode mode (defaults to `Auto`).
    #[serde(default)]
    pub viewer_decode_mode: CodecPreference,
    /// Default viewer video quality preset (defaults to `AutoAbr`).
    #[serde(default)]
    pub quality_preset: QualityPreset,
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
    /// Log verbosity (`off`, `error`, `warn`, `info`, `debug`, `trace`) or custom `RUST_LOG` filter expression.
    #[serde(default = "default_log_level")]
    pub log_level: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        let hostname = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "relaydesk-node".to_string());
        Self {
            server_host: String::new(),
            use_tls: true,
            username: String::new(),
            auth_token: None,
            http_proxy: None,
            tls_sni_override: None,
            tls_cert_sha256: None,
            tls_insecure_skip_verify: false,
            device_id: uuid::Uuid::new_v4().simple().to_string(),
            device_name: hostname,
            direct_port: 21121,
            direct_token: None,
            wayland_restore_token: None,
            bitrate_bps: 3_000_000,
            max_fps: 30,
            host_encode_mode: HostEncodeMode::Auto,
            viewer_video_codec: VideoCodecPreference::Auto,
            viewer_decode_mode: CodecPreference::Auto,
            quality_preset: QualityPreset::AutoAbr,
            minimize_to_tray: true,
            saved_devices: Vec::new(),
            dark_mode: false,
            language: UiLanguage::Zh,
            privacy_blackout: false,
            log_level: default_log_level(),
        }
    }
}

static APP_DATA_DIR_OVERRIDE: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);

impl AppConfig {
    /// Build a [`ServerEndpoint`](crate::transport::ws_client::ServerEndpoint) when `server_host` is configured.
    pub fn server_endpoint(&self) -> Option<crate::transport::ws_client::ServerEndpoint> {
        (!self.server_host.trim().is_empty()).then(|| crate::transport::ws_client::ServerEndpoint {
            host: self.server_host.clone(),
            use_tls: self.use_tls,
            http_proxy: self.http_proxy.clone(),
            tls_sni_override: self.tls_sni_override.clone(),
            tls_cert_sha256: self.tls_cert_sha256.clone(),
            tls_insecure_skip_verify: self.tls_insecure_skip_verify,
        })
    }

    /// Convert persisted desktop config into a runtime [`HostConfig`](crate::host::HostConfig).
    #[cfg(feature = "host")]
    pub fn to_host_config(&self) -> crate::host::HostConfig {
        let (enc_pref, vcodec_pref) = self.host_encode_mode.to_encoder_prefs();
        crate::host::HostConfig {
            device_id: self.device_id.clone(),
            device_name: self.device_name.clone(),
            server: self.server_endpoint(),
            auth_token: self.auth_token.clone(),
            direct_port: self.direct_port,
            direct_token: self.direct_token.clone(),
            encoder_cfg: crate::codec::EncoderConfig {
                bitrate_bps: self.bitrate_bps,
                max_fps: self.max_fps as f32,
                skip_identical_frames: true,
                preference: enc_pref,
            },
            video_codec_preference: vcodec_pref,
            enable_lan_discovery: true,
            advertise_lan: true,
            privacy_blackout: self.privacy_blackout,
        }
    }

    /// Register an explicit writable app data directory (e.g. from Android/mobile app storage)
    /// used by [`Self::os_config_path`] and mobile downloads fallback.
    pub fn set_app_data_dir_override(dir: PathBuf) {
        if let Ok(mut slot) = APP_DATA_DIR_OVERRIDE.write() {
            *slot = Some(dir);
        }
    }

    /// Return the configured app data directory override, if any.
    pub fn app_data_dir_override() -> Option<PathBuf> {
        APP_DATA_DIR_OVERRIDE.read().ok().and_then(|g| g.clone())
    }

    /// OS-standard per-user config path used as fallback when `<exe_dir>` is read-only,
    /// a protected system install directory (e.g. `Program Files`, `/usr/bin`), or a Cargo
    /// test binary directory.
    pub fn os_config_path() -> PathBuf {
        if let Some(dir) = Self::app_data_dir_override() {
            return dir.join(CONFIG_FILE_NAME);
        }
        let non_empty = |key: &str| std::env::var_os(key).filter(|v| !v.is_empty());
        let base = non_empty("APPDATA")
            .or_else(|| non_empty("XDG_CONFIG_HOME"))
            .map(PathBuf::from)
            .or_else(|| non_empty("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(std::env::temp_dir);
        base.join("relaydesk").join(CONFIG_FILE_NAME)
    }

    /// OS-standard machine-wide config path used as fallback by Windows Service (Session 0)
    /// when the service executable resides in a protected or unwritable directory.
    pub fn os_shared_service_path() -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            let base = std::env::var_os("ProgramData")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
            base.join("relaydesk").join(CONFIG_FILE_NAME)
        }
        #[cfg(not(target_os = "windows"))]
        {
            PathBuf::from("/etc/relaydesk").join(CONFIG_FILE_NAME)
        }
    }

    /// Shared config path used by Windows Service (Session 0) for a given service executable.
    /// Uses portable `<exe_dir>/config.json` when `<exe_dir>` is writable and not a protected
    /// system directory, falling back to [`Self::os_shared_service_path`] otherwise.
    pub fn shared_service_path_for_exe(exe_path: Option<&Path>) -> PathBuf {
        resolve_portable_path(exe_path, Self::os_shared_service_path())
    }

    /// Machine-wide shared config path used by Windows Service (Session 0) so both the
    /// SYSTEM service and the desktop GUI read/write the same credentials and settings.
    /// Prefers portable `<exe_dir>/config.json` when writable, falling back to
    /// [`Self::os_shared_service_path`] for protected/read-only install locations.
    pub fn shared_service_path() -> PathBuf {
        let exe = std::env::current_exe().ok();
        Self::shared_service_path_for_exe(exe.as_deref())
    }

    /// Default config path for GUI and `--host-only` runs.
    /// Portable by default (`<exe_dir>/config.json`), falling back to [`Self::os_config_path`]
    /// when `<exe_dir>` is read-only, a protected system directory, or a Cargo test directory.
    pub fn default_path() -> PathBuf {
        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            Self::os_config_path()
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            let exe = std::env::current_exe().ok();
            resolve_portable_path(exe.as_deref(), Self::os_config_path())
        }
    }

    pub fn load_or_default(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create config dir {}", parent.display())
                })?;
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

fn resolve_portable_path(exe_path: Option<&Path>, fallback: PathBuf) -> PathBuf {
    let protected = protected_system_dirs();
    resolve_portable_path_with(exe_path, fallback, &protected, cfg!(target_os = "windows"))
}

fn resolve_portable_path_with(
    exe_path: Option<&Path>,
    fallback: PathBuf,
    protected_roots: &[PathBuf],
    windows_style: bool,
) -> PathBuf {
    let Some(exe) = exe_path else {
        return fallback;
    };
    if is_cargo_test_exe(exe) {
        return fallback;
    }
    let Some(exe_dir) = exe.parent() else {
        return fallback;
    };
    if exe_dir.as_os_str().is_empty()
        || is_dir_in_protected_roots(exe_dir, protected_roots, windows_style)
    {
        return fallback;
    }
    if is_portable_config_writable(exe_dir) {
        exe_dir.join(CONFIG_FILE_NAME)
    } else {
        fallback
    }
}

/// Detect Cargo test harness binaries (`.../deps/<crate>-<16-hex-hash>[.exe]`,
/// `.../build/<pkg>/<16-hex-hash>/out/<crate>-<16-hex-hash>[.exe]`, or
/// `rustdoctest*/rust_out`) so `cargo test` never probes or reads/writes a stale
/// `config.json` inside Cargo's internal test binary directories.
fn is_cargo_test_exe(exe_path: &Path) -> bool {
    let Some(parent) = exe_path.parent() else {
        return false;
    };
    let Some(parent_name) = parent.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    if parent_name.starts_with("rustdoctest") {
        return true;
    }
    let has_16_hex = |s: &str| s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit());
    let Some(stem) = exe_path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let Some((_, hash)) = stem.rsplit_once('-') else {
        return false;
    };
    if !has_16_hex(hash) {
        return false;
    }
    if parent_name.eq_ignore_ascii_case("deps") {
        return true;
    }
    if parent_name.eq_ignore_ascii_case("out")
        && let Some(gp_name) = parent
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            && has_16_hex(gp_name) {
                return true;
            }
    false
}

fn protected_system_dirs() -> Vec<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        let mut dirs = Vec::new();
        for var in [
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramW6432",
            "SystemRoot",
            "WINDIR",
        ] {
            if let Some(val) = std::env::var_os(var).filter(|v| !v.is_empty()) {
                dirs.push(PathBuf::from(val));
            }
        }
        if dirs.is_empty() {
            dirs.push(PathBuf::from(r"C:\Program Files"));
            dirs.push(PathBuf::from(r"C:\Program Files (x86)"));
            dirs.push(PathBuf::from(r"C:\Windows"));
        }
        dirs
    }
    #[cfg(target_os = "macos")]
    {
        vec![
            PathBuf::from("/Applications"),
            PathBuf::from("/System"),
            PathBuf::from("/bin"),
            PathBuf::from("/sbin"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/usr/sbin"),
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/usr/local/sbin"),
        ]
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        vec![
            PathBuf::from("/bin"),
            PathBuf::from("/sbin"),
            PathBuf::from("/usr/bin"),
            PathBuf::from("/usr/sbin"),
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/usr/local/sbin"),
            PathBuf::from("/data/app"),
            PathBuf::from("/system"),
        ]
    }
}

fn is_dir_in_protected_roots(dir: &Path, roots: &[PathBuf], windows_style: bool) -> bool {
    roots.iter().any(|root| path_is_under(dir, root, windows_style))
}

fn path_is_under(path: &Path, root: &Path, windows_style: bool) -> bool {
    if windows_style {
        let norm = |p: &Path| -> Vec<String> {
            let s = p.to_string_lossy();
            let s = s.strip_prefix(r"\\?\").unwrap_or(&s);
            s.split(['\\', '/'])
                .filter(|seg| !seg.is_empty() && *seg != ".")
                .map(|seg| seg.to_ascii_lowercase())
                .collect()
        };
        let p_parts = norm(path);
        let r_parts = norm(root);
        !r_parts.is_empty()
            && p_parts.len() >= r_parts.len()
            && p_parts[..r_parts.len()] == r_parts[..]
    } else {
        path.starts_with(root)
    }
}

fn is_portable_config_writable(dir: &Path) -> bool {
    let candidate = dir.join(CONFIG_FILE_NAME);
    if candidate.is_file() {
        return std::fs::OpenOptions::new()
            .append(true)
            .open(&candidate)
            .is_ok();
    }
    if candidate.exists() {
        // E.g. a directory named `config.json` sits next to the binary.
        return false;
    }
    is_dir_writable(dir)
}

fn is_dir_writable(dir: &Path) -> bool {
    let pid = std::process::id();
    for _ in 0..4 {
        let seq = WRITE_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        let probe = dir.join(format!(".relaydesk-write-test-{pid}-{seq}.tmp"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)
        {
            Ok(file) => {
                drop(file);
                let _ = std::fs::remove_file(&probe);
                return true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return false,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "relaydesk-cfg-test-{label}-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let cfg = self.path.join(CONFIG_FILE_NAME);
                if cfg.is_file() {
                    let _ = std::fs::set_permissions(&cfg, std::fs::Permissions::from_mode(0o644));
                }
                let _ =
                    std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o755));
            }
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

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

    #[test]
    fn portable_path_uses_writable_exe_dir_and_cleans_up_probe() {
        let dir = TempDirGuard::new("writable");
        let exe = dir.path.join("relaydesk-app");
        let fallback = PathBuf::from("/fallback/relaydesk/config.json");

        let resolved = resolve_portable_path_with(Some(&exe), fallback.clone(), &[], false);
        assert_eq!(resolved, dir.path.join("config.json"));

        // Write probe file must be removed immediately after checking.
        let leftover: Vec<_> = std::fs::read_dir(&dir.path)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(leftover.is_empty(), "unexpected leftover files: {leftover:?}");

        // Saving and reloading at the portable path works cleanly.
        let cfg = AppConfig {
            username: "portable-user".into(),
            ..Default::default()
        };
        cfg.save(&resolved).unwrap();
        let loaded = AppConfig::load_or_default(&resolved);
        assert_eq!(loaded.username, "portable-user");

        // Existing writable config.json is reused without touching its content.
        let resolved_again = resolve_portable_path_with(Some(&exe), fallback, &[], false);
        assert_eq!(resolved_again, dir.path.join("config.json"));
        let loaded_again = AppConfig::load_or_default(&resolved_again);
        assert_eq!(loaded_again.username, "portable-user");
    }

    #[test]
    fn portable_path_falls_back_when_dir_missing_or_config_is_directory() {
        let dir = TempDirGuard::new("edge");
        let fallback = PathBuf::from("/fallback/relaydesk/config.json");

        // None exe_path falls back.
        assert_eq!(
            resolve_portable_path_with(None, fallback.clone(), &[], false),
            fallback
        );

        // Missing exe_dir falls back.
        let missing_exe = dir.path.join("nonexistent").join("relaydesk-app");
        assert_eq!(
            resolve_portable_path_with(Some(&missing_exe), fallback.clone(), &[], false),
            fallback
        );

        // A directory named `config.json` next to the binary falls back.
        std::fs::create_dir_all(dir.path.join("config.json")).unwrap();
        let exe = dir.path.join("relaydesk-app");
        assert_eq!(
            resolve_portable_path_with(Some(&exe), fallback.clone(), &[], false),
            fallback
        );
    }

    #[cfg(unix)]
    #[test]
    fn portable_path_falls_back_on_readonly_dir_or_readonly_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDirGuard::new("readonly-dir");
        std::fs::set_permissions(&dir.path, std::fs::Permissions::from_mode(0o555)).unwrap();

        // Skip permission assertions only if the current user can still write to a 0555 dir (e.g. root).
        if is_dir_writable(&dir.path) {
            return;
        }

        let fallback = PathBuf::from("/fallback/relaydesk/config.json");
        let exe = dir.path.join("relaydesk-app");
        assert_eq!(
            resolve_portable_path_with(Some(&exe), fallback.clone(), &[], false),
            fallback
        );

        // Writable dir with an existing read-only config.json also falls back cleanly.
        let dir2 = TempDirGuard::new("readonly-file");
        let cfg_file = dir2.path.join("config.json");
        std::fs::write(&cfg_file, "{}").unwrap();
        std::fs::set_permissions(&cfg_file, std::fs::Permissions::from_mode(0o444)).unwrap();

        let exe2 = dir2.path.join("relaydesk-app");
        assert_eq!(
            resolve_portable_path_with(Some(&exe2), fallback.clone(), &[], false),
            fallback
        );
    }

    #[test]
    fn protected_system_dirs_match_windows_and_unix_correctly() {
        let win_roots = vec![
            PathBuf::from(r"C:\Program Files"),
            PathBuf::from(r"C:\Program Files (x86)"),
            PathBuf::from(r"C:\Windows"),
        ];
        assert!(is_dir_in_protected_roots(
            Path::new(r"C:\Program Files\RelayDesk"),
            &win_roots,
            true
        ));
        assert!(is_dir_in_protected_roots(
            Path::new(r"\\?\c:\program files\relaydesk"),
            &win_roots,
            true
        ));
        assert!(is_dir_in_protected_roots(
            Path::new(r"C:\Program Files (x86)\RelayDesk"),
            &win_roots,
            true
        ));
        assert!(is_dir_in_protected_roots(
            Path::new(r"C:\Windows\System32"),
            &win_roots,
            true
        ));
        // Component boundary: must NOT falsely match sibling directories or other drives.
        assert!(!is_dir_in_protected_roots(
            Path::new(r"C:\Program Files Custom\RelayDesk"),
            &win_roots,
            true
        ));
        assert!(!is_dir_in_protected_roots(
            Path::new(r"D:\Tools\RelayDesk"),
            &win_roots,
            true
        ));

        let unix_roots = vec![
            PathBuf::from("/usr/bin"),
            PathBuf::from("/usr/local/bin"),
            PathBuf::from("/data/app"),
            PathBuf::from("/system"),
        ];
        assert!(is_dir_in_protected_roots(
            Path::new("/usr/bin"),
            &unix_roots,
            false
        ));
        assert!(is_dir_in_protected_roots(
            Path::new("/data/app/~~abc/io.relaydesk.app-xyz/lib/arm64"),
            &unix_roots,
            false
        ));
        assert!(is_dir_in_protected_roots(
            Path::new("/usr/local/bin"),
            &unix_roots,
            false
        ));
        assert!(!is_dir_in_protected_roots(
            Path::new("/usr/bin2"),
            &unix_roots,
            false
        ));
        assert!(!is_dir_in_protected_roots(
            Path::new("/home/user/relaydesk"),
            &unix_roots,
            false
        ));

        // Even if a directory is writable on disk, listing it as protected forces fallback.
        let dir = TempDirGuard::new("protected-override");
        let exe = dir.path.join("relaydesk-app");
        let fallback = PathBuf::from("/fallback/relaydesk/config.json");
        assert_eq!(
            resolve_portable_path_with(
                Some(&exe),
                fallback.clone(),
                std::slice::from_ref(&dir.path),
                false,
            ),
            fallback
        );
    }

    #[test]
    fn cargo_test_exe_detection_skips_deps_and_allows_real_binaries() {
        assert!(is_cargo_test_exe(Path::new(
            "/home/gewei/RelayDesk/target/debug/deps/relaydesk_core-0123456789abcdef"
        )));
        assert!(is_cargo_test_exe(Path::new(
            "/home/gewei/RelayDesk/target/release/deps/relaydesk_app-FEDCBA9876543210.exe"
        )));
        assert!(is_cargo_test_exe(Path::new(
            "/home/gewei/RelayDesk/target/debug/build/relaydesk-core/e2e7b677bac2a9e3/out/relaydesk_core-e2e7b677bac2a9e3"
        )));
        assert!(is_cargo_test_exe(Path::new(
            "/tmp/rustdoctestAbCd12/rust_out"
        )));

        // Normal build outputs and user folders must remain portable.
        assert!(!is_cargo_test_exe(Path::new(
            "/home/gewei/RelayDesk/target/debug/relaydesk-app"
        )));
        assert!(!is_cargo_test_exe(Path::new(
            "/home/gewei/RelayDesk/target/release/relaydesk-app.exe"
        )));
        assert!(!is_cargo_test_exe(Path::new("/opt/deps/relaydesk-app")));
        assert!(!is_cargo_test_exe(Path::new("/opt/out/relaydesk-app")));

        // Under `cargo test`, default_path and shared_service_path must never target Cargo's test dirs.
        let current_exe = std::env::current_exe().unwrap();
        assert!(
            is_cargo_test_exe(&current_exe),
            "expected cargo test exe detection for {}",
            current_exe.display()
        );
        let exe_dir = current_exe.parent().unwrap();
        let default_p = AppConfig::default_path();
        let service_p = AppConfig::shared_service_path();
        assert_eq!(default_p, AppConfig::os_config_path());
        assert_eq!(service_p, AppConfig::os_shared_service_path());
        assert!(!default_p.starts_with(exe_dir));
        assert!(!service_p.starts_with(exe_dir));
    }

    #[test]
    fn shared_service_path_for_exe_prefers_portable_when_writable() {
        let dir = TempDirGuard::new("svc-portable");
        let exe = dir.path.join("relaydesk-app");
        assert_eq!(
            AppConfig::shared_service_path_for_exe(Some(&exe)),
            dir.path.join("config.json")
        );
    }

    #[test]
    fn legacy_virtual_display_field_in_json_is_ignored_cleanly() {
        let mut val = serde_json::to_value(AppConfig::default()).unwrap();
        let obj = val.as_object_mut().unwrap();
        obj.insert("device_name".into(), serde_json::json!("win-box"));
        obj.insert("privacy_blackout".into(), serde_json::json!(true));
        obj.insert("virtual_display".into(), serde_json::json!(false));
        obj.remove("quality_preset");
        obj.remove("host_encode_mode");
        obj.remove("viewer_video_codec");
        obj.remove("viewer_decode_mode");
        let cfg: AppConfig =
            serde_json::from_value(val).expect("legacy config with virtual_display should parse");
        assert_eq!(cfg.device_name, "win-box");
        assert!(cfg.privacy_blackout);
        assert_eq!(cfg.quality_preset, QualityPreset::AutoAbr);
        assert_eq!(cfg.host_encode_mode, HostEncodeMode::Auto);
        assert_eq!(cfg.viewer_video_codec, VideoCodecPreference::Auto);
        assert_eq!(cfg.viewer_decode_mode, CodecPreference::Auto);
        assert_eq!(cfg.log_level, "info");
    }

    #[test]
    fn log_level_defaults_roundtrips_presets_and_custom_filters() {
        assert_eq!(LogLevel::parse("DEBUG"), Some(LogLevel::Debug));
        assert_eq!(LogLevel::parse("  off "), Some(LogLevel::Off));
        assert_eq!(LogLevel::parse("relaydesk_core=trace,info"), None);

        for raw in ["off", "error", "warn", "info", "debug", "trace", "relaydesk_core=trace,info"] {
            let cfg = AppConfig {
                log_level: raw.to_string(),
                ..Default::default()
            };
            let json = serde_json::to_string(&cfg).unwrap();
            let parsed: AppConfig = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed.log_level, raw);
        }
    }

    #[test]
    fn host_and_viewer_codec_settings_roundtrip_in_config_json() {
        for host_mode in [
            HostEncodeMode::Auto,
            HostEncodeMode::H264Only,
            HostEncodeMode::SoftwareOnly,
        ] {
            for vcodec in [VideoCodecPreference::Auto, VideoCodecPreference::H264Only] {
                for dmode in [
                    CodecPreference::Auto,
                    CodecPreference::HardwareOnly,
                    CodecPreference::SoftwareOnly,
                ] {
                    let cfg = AppConfig {
                        quality_preset: QualityPreset::Balanced,
                        host_encode_mode: host_mode,
                        viewer_video_codec: vcodec,
                        viewer_decode_mode: dmode,
                        ..Default::default()
                    };
                    let json = serde_json::to_string(&cfg).unwrap();
                    let parsed: AppConfig = serde_json::from_str(&json).unwrap();
                    assert_eq!(parsed.quality_preset, QualityPreset::Balanced);
                    assert_eq!(parsed.host_encode_mode, host_mode);
                    assert_eq!(parsed.viewer_video_codec, vcodec);
                    assert_eq!(parsed.viewer_decode_mode, dmode);
                }
            }
        }
    }
}
