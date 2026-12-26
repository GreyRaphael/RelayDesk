use crate::bridge::{AutoConnectRequest, PlatformBridge, platform_bridge};
use crate::i18n::Tr;
use crate::video_renderer::{ScaleMode, VideoFrameHub, choose_best_resolution};
use nsh_base::{Terminal, TerminalApi};
use nsh_core::prelude::*;
use relaydesk_core::{
    HostStatus,
    codec::CodecPreference,
    config::{AppConfig, SavedDeviceKind, UiLanguage},
    file_transfer::default_downloads_dir,
    transport::{
        TransportKind,
        api_client::RelayApiClient,
        lan::{DiscoveredLanPeer, local_lan_ipv4s, scan_lan_peers},
        ws_client::ServerEndpoint,
    },
    tunnel::TunnelRuleInfo,
    viewer::{ConnectTarget, QualityPreset, ViewerEvent, ViewerHandle, ViewerSession},
};
use relaydesk_proto::{
    DeviceInfo, DisplayInfo, DisplayResolution, FileConflictPolicy, FileEntry,
};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tracing::{info, warn};

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalMode {
    Closed,
    Split,
    Full,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TransferItem {
    pub id: u64,
    pub name: String,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub is_upload: bool,
    pub finished: Option<(bool, String)>,
}

/// Active remote viewer session state (one tab per connected device).
#[derive(Clone)]
pub struct SessionTab {
    pub id: u64,
    pub target_key: String,
    pub title: Signal<String>,
    pub remote_os: Signal<String>,
    pub handle: ViewerHandle,
    pub video_hub: Arc<VideoFrameHub>,

    // Telemetry & connection status
    pub connected: Signal<bool>,
    pub transport: Signal<Option<TransportKind>>,
    pub decoder_backend: Signal<String>,
    pub remote_size: Signal<(u32, u32)>,
    pub fps: Signal<f32>,
    pub rtt_ms: Signal<u64>,
    pub kbps: Signal<u32>,
    pub reconnecting: Signal<Option<(u32, u64, String)>>,
    pub disconnected: Signal<Option<String>>,
    pub notice: Signal<Option<String>>,

    // Displays & resolutions
    pub displays: Signal<Vec<DisplayInfo>>,
    pub active_display: Signal<u32>,
    pub modes: Signal<Vec<DisplayResolution>>,
    pub is_headless: Signal<bool>,
    pub initial_res: Signal<Option<(u32, u32)>>,
    pub auto_res_tried: Signal<bool>,

    // Toolbar & panel visibility
    pub scale_mode: Signal<ScaleMode>,
    pub quality_preset: Signal<QualityPreset>,
    pub show_conn_info: Signal<bool>,
    pub show_res_menu: Signal<bool>,
    pub show_shortcuts: Signal<bool>,
    pub show_files: Signal<bool>,
    pub show_tunnels: Signal<bool>,
    pub terminal_mode: Signal<TerminalMode>,
    pub toolbar_collapsed: Signal<bool>,
    pub fullscreen: Signal<bool>,
    pub key_grab_enabled: Signal<bool>,

    // Mobile Mouse Mode & 2-state Input (Active Input vs Inactive Input)
    pub zoom: Signal<f32>,
    pub pan_x: Signal<f32>,
    pub pan_y: Signal<f32>,
    pub mobile_input_active: Signal<bool>,
    pub mobile_keys_fn: Signal<bool>,
    pub mobile_show_virtual_mouse: Signal<bool>,
    pub mobile_show_lr_buttons: Signal<bool>,
    pub mobile_gesture_help: Signal<bool>,
    pub mobile_toolbar_expanded: Signal<bool>,
    pub mobile_more_menu: Signal<bool>,
    pub mobile_wheel_offset_y: Signal<f32>,
    pub virtual_ctrl: Signal<bool>,
    pub virtual_alt: Signal<bool>,
    pub virtual_shift: Signal<bool>,
    pub virtual_meta: Signal<bool>,
    pub canvas_bounds: Signal<(f32, f32)>,
    pub has_remote_cursor: Signal<bool>,
    pub last_local_mouse_at: Rc<Cell<Option<Instant>>>,
    pub desktop_mouse_up_hook: Rc<RefCell<Option<Rc<dyn Fn(MouseButton)>>>>,

    // Files drawer state
    pub remote_path: Signal<String>,
    pub remote_parent: Signal<Option<String>>,
    pub remote_entries: Signal<Vec<FileEntry>>,
    pub files_loading: Signal<bool>,
    pub files_error: Signal<Option<String>>,
    pub transfers: Signal<Vec<TransferItem>>,
    pub conflict_policy: Signal<FileConflictPolicy>,
    pub local_download_dir: Signal<PathBuf>,
    pub mkdir_text: Signal<String>,
    pub renaming_path: Signal<Option<String>>,
    pub rename_text: Signal<String>,
    pub staged_temp_uploads: Rc<RefCell<HashMap<String, VecDeque<PathBuf>>>>,

    // Remote Terminal (PTY) state
    pub term_id: Signal<u32>,
    pub term_ref: ComponentRef<Terminal>,
    pub term_open_sent: Signal<bool>,
    pub term_exit_msg: Signal<Option<String>>,
    pub term_cols: Signal<u16>,
    pub term_rows: Signal<u16>,
    pub term_pending: Rc<RefCell<Vec<Vec<u8>>>>,
    pub term_history: Rc<RefCell<Vec<u8>>>,

    // TCP Tunnels state
    pub tunnels: Signal<Vec<TunnelRuleInfo>>,
    pub tunnel_local_port: Signal<String>,
    pub tunnel_target_host: Signal<String>,
    pub tunnel_target_port: Signal<String>,
}

impl PartialEq for SessionTab {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl SessionTab {
    pub fn open_or_restart_terminal(&self, cols: u16, rows: u16) {
        let prev = self.term_id.get_untracked();
        if prev > 0 && self.term_open_sent.get_untracked() {
            self.handle.close_terminal(prev);
        }
        let next_id = prev.saturating_add(1).max(1);
        self.term_id.set(next_id);
        self.term_open_sent.set(true);
        self.term_exit_msg.set(None);
        self.term_pending.borrow_mut().clear();
        self.term_history.borrow_mut().clear();
        if let Some(api) = self.term_ref.api::<TerminalApi>() {
            api.reset();
        }
        let c = cols.clamp(20, 400);
        let r = rows.clamp(6, 200);
        self.handle.open_terminal(next_id, c, r);
    }

    pub fn set_terminal_mode(&self, next: TerminalMode) {
        let prev = self.terminal_mode.get_untracked();
        if prev == next {
            return;
        }
        self.terminal_mode.set(next);
        let cols = self.term_cols.get_untracked();
        let rows = self.term_rows.get_untracked();
        match next {
            TerminalMode::Closed => {
                if prev == TerminalMode::Full {
                    self.handle.set_stream_paused(false);
                }
            }
            TerminalMode::Split => {
                if prev == TerminalMode::Full {
                    self.handle.set_stream_paused(false);
                }
                if self.connected.get_untracked() && !self.term_open_sent.get_untracked() {
                    self.open_or_restart_terminal(cols, rows);
                }
            }
            TerminalMode::Full => {
                self.handle.set_stream_paused(true);
                if self.connected.get_untracked() && !self.term_open_sent.get_untracked() {
                    self.open_or_restart_terminal(cols, rows);
                }
            }
        }
    }

    /// Replay buffered PTY history into a freshly mounted [`Terminal`] widget and drain
    /// `term_pending`. Returns `true` once `term_ref` is bound.
    pub fn hydrate_mounted_terminal(&self) -> bool {
        let Some(api) = self.term_ref.api::<TerminalApi>() else {
            return false;
        };
        self.term_pending.borrow_mut().clear();
        let history = self.term_history.borrow().clone();
        if !history.is_empty() {
            // Reset first so output that arrived between mount and hydration is never duplicated.
            api.reset();
            api.write_bytes(&history);
        }
        true
    }

    pub fn focus_terminal(&self) {
        if let Some(api) = self.term_ref.api::<TerminalApi>() {
            api.focus();
        }
    }

    pub fn clear_terminal_input(&self) {
        if let Some(api) = self.term_ref.api::<TerminalApi>() {
            api.clear_input();
        }
    }

    pub fn push_terminal_output(&self, data: Vec<u8>) {
        const MAX_TERM_HISTORY: usize = 64 * 1024;
        {
            let mut hist = self.term_history.borrow_mut();
            hist.extend_from_slice(&data);
            if hist.len() > MAX_TERM_HISTORY {
                let mut drop_n = hist.len() - MAX_TERM_HISTORY;
                if let Some(rel_nl) = hist[drop_n..].iter().take(512).position(|&b| b == b'\n') {
                    drop_n += rel_nl + 1;
                }
                hist.drain(..drop_n);
            }
        }
        if let Some(api) = self.term_ref.api::<TerminalApi>() {
            let pending: Vec<Vec<u8>> = self.term_pending.borrow_mut().drain(..).collect();
            for chunk in pending {
                api.write_bytes(&chunk);
            }
            api.write_bytes(&data);
        } else {
            let mut pend = self.term_pending.borrow_mut();
            pend.push(data);
            if pend.len() > 256 {
                let drop_n = pend.len() - 256;
                pend.drain(..drop_n);
            }
        }
    }

    pub fn register_temp_upload(&self, remote_name: String, path: PathBuf) {
        self.staged_temp_uploads
            .borrow_mut()
            .entry(remote_name)
            .or_default()
            .push_back(path);
    }

    pub fn take_and_remove_temp_upload(&self, remote_name: &str) {
        let popped = {
            let mut map = self.staged_temp_uploads.borrow_mut();
            if let Some(q) = map.get_mut(remote_name) {
                let p = q.pop_front();
                if q.is_empty() {
                    map.remove(remote_name);
                }
                p
            } else {
                None
            }
        };
        if let Some(path) = popped {
            remove_temp_upload_async(path);
        }
    }

    pub fn cleanup_all_temp_uploads(&self) {
        let paths: Vec<PathBuf> = self
            .staged_temp_uploads
            .borrow_mut()
            .drain()
            .flat_map(|(_, q)| q)
            .collect();
        if !paths.is_empty() {
            remove_temp_uploads_async(paths);
        }
    }

    pub fn close_and_disconnect(&self) {
        if self.term_open_sent.get_untracked() {
            let tid = self.term_id.get_untracked();
            if tid > 0 {
                self.handle.close_terminal(tid);
            }
            self.term_open_sent.set(false);
        }
        self.cleanup_all_temp_uploads();
        self.handle.disconnect();
    }

    pub fn sync_video_transform(&self) {
        self.video_hub.set_view_transform(
            self.scale_mode.get_untracked(),
            self.zoom.get_untracked(),
            self.pan_x.get_untracked(),
            self.pan_y.get_untracked(),
        );
    }

    pub fn active_transfer_count(&self) -> usize {
        self.transfers
            .get()
            .iter()
            .filter(|t| t.finished.is_none())
            .count()
    }

    /// True when any desktop overlay/drawer/popover or terminal Full/disconnect state covers the canvas.
    pub fn has_desktop_blocking_overlay(&self, settings_open: bool) -> bool {
        settings_open
            || self.show_files.get()
            || self.show_tunnels.get()
            || self.show_res_menu.get()
            || self.show_conn_info.get()
            || self.terminal_mode.get() == TerminalMode::Full
            || self.disconnected.get().is_some()
    }

    pub fn has_desktop_blocking_overlay_untracked(&self, settings_open: bool) -> bool {
        settings_open
            || self.show_files.get_untracked()
            || self.show_tunnels.get_untracked()
            || self.show_res_menu.get_untracked()
            || self.show_conn_info.get_untracked()
            || self.terminal_mode.get_untracked() == TerminalMode::Full
            || self.disconnected.get_untracked().is_some()
    }

    /// True when the OS low-level `key_grab` hook should stay armed for this tab.
    pub fn is_desktop_key_grab_eligible(&self, settings_open: bool, window_focused: bool) -> bool {
        window_focused
            && self.key_grab_enabled.get()
            && !self.has_desktop_blocking_overlay(settings_open)
    }

    /// True when the desktop video canvas may automatically grab keyboard focus (also excludes Split terminal).
    pub fn is_desktop_canvas_focus_eligible_untracked(&self, settings_open: bool) -> bool {
        !self.has_desktop_blocking_overlay_untracked(settings_open)
            && self.terminal_mode.get_untracked() == TerminalMode::Closed
    }

    /// Forward an in-window mouse-up event to this tab's `DesktopInputState` so drags released
    /// over toolbars, popovers, drawers, or tabs never stick down remotely.
    pub fn release_desktop_mouse_button(&self, btn: MouseButton) {
        let cb = self.desktop_mouse_up_hook.borrow().clone();
        if let Some(f) = cb {
            f(btn);
        }
    }
}

/// Global reactive store for RelayDesk across Desktop and Android.
#[derive(Clone)]
pub struct AppState {
    pub app_owner: Owner,
    pub bridge: Arc<dyn PlatformBridge>,
    pub config_path: Signal<PathBuf>,
    config_data: Rc<RefCell<AppConfig>>,
    pub config_rev: Signal<u64>,

    // Theme & language
    pub dark_mode: Signal<bool>,
    pub language: Signal<UiLanguage>,

    // Navigation & overlays
    pub show_login: Signal<bool>,
    pub settings_open: Signal<bool>,
    pub pin_prompt_dismisser: Rc<RefCell<Option<Rc<dyn Fn() -> bool>>>>,
    pub active_tab: Signal<Option<u64>>, // None = Devices dashboard
    pub sessions: Signal<Vec<SessionTab>>,
    pub toast: Signal<Option<String>>,

    // Login form
    pub server_input: Signal<String>,
    pub username_input: Signal<String>,
    pub password_input: Signal<String>,
    pub proxy_input: Signal<String>,
    pub tls_sni_input: Signal<String>,
    pub tls_pin_input: Signal<String>,
    pub tls_insecure_input: Signal<bool>,
    pub show_proxy: Signal<bool>,
    pub signing_in: Signal<bool>,
    pub login_error: Signal<Option<String>>,

    // Settings inputs
    pub device_name_input: Signal<String>,
    pub lan_pin_input: Signal<String>,

    // Devices & LAN discovery
    pub search_query: Signal<String>,
    pub devices: Signal<Vec<DeviceInfo>>,
    pub devices_loading: Signal<bool>,
    pub lan_peers: Signal<Vec<DiscoveredLanPeer>>,
    pub lan_scanning: Signal<bool>,
    pub remembered_lan_pins: Rc<RefCell<HashMap<String, String>>>,

    // Quick LAN Direct bar
    pub direct_open: Signal<bool>,
    pub direct_ip: Signal<String>,
    pub direct_pin: Signal<String>,

    // Desktop-only host & Windows Service / VDD state
    pub host_running: Signal<bool>,
    pub host_status: Signal<HostStatus>,
    pub local_lan_addrs: Signal<Vec<String>>,
    pub copied_lan: Signal<bool>,
    pub copied_pin: Signal<bool>,
    pub pin_revealed: Signal<bool>,
    pub service_running: Signal<bool>,
    pub vdd_installed: Signal<bool>,
    pub vdd_count: Signal<usize>,
}

impl AppState {
    pub fn init() -> Self {
        relaydesk_core::init_tls_provider();

        // On mobile (Android), register NSH's writable app data directory for AppConfig & downloads.
        if let Some(dir) = data_dir() {
            let _ = std::fs::create_dir_all(&dir);
            if cfg!(any(target_os = "android", target_os = "ios")) {
                AppConfig::set_app_data_dir_override(dir);
            }
        }

        let bridge = platform_bridge();
        let cfg_path = bridge
            .running_windows_service_config_path()
            .unwrap_or_else(|| bridge.initial_config_path());
        let cfg = AppConfig::load_or_default(&cfg_path);

        let app_owner = Owner::current();
        let dark_mode = signal(cfg.dark_mode);
        let language = signal(cfg.language);

        let state = Self {
            app_owner,
            bridge: Arc::clone(&bridge),
            config_path: signal(cfg_path),
            server_input: signal(cfg.server_host.clone()),
            username_input: signal(cfg.username.clone()),
            password_input: signal(String::new()),
            proxy_input: signal(cfg.http_proxy.clone().unwrap_or_default()),
            tls_sni_input: signal(cfg.tls_sni_override.clone().unwrap_or_default()),
            tls_pin_input: signal(cfg.tls_cert_sha256.clone().unwrap_or_default()),
            tls_insecure_input: signal(cfg.tls_insecure_skip_verify),
            show_proxy: signal(
                cfg.http_proxy.is_some()
                    || cfg.tls_sni_override.is_some()
                    || cfg.tls_cert_sha256.is_some()
                    || cfg.tls_insecure_skip_verify,
            ),
            signing_in: signal(false),
            login_error: signal(None),
            device_name_input: signal(cfg.device_name.clone()),
            lan_pin_input: signal(cfg.direct_token.clone().unwrap_or_default()),
            show_login: signal(false),
            settings_open: signal(false),
            pin_prompt_dismisser: Rc::new(RefCell::new(None)),
            active_tab: signal(None),
            sessions: signal(Vec::new()),
            toast: signal(None),
            search_query: signal(String::new()),
            devices: signal(Vec::new()),
            devices_loading: signal(false),
            lan_peers: signal(Vec::new()),
            lan_scanning: signal(false),
            remembered_lan_pins: Rc::new(RefCell::new(HashMap::new())),
            direct_open: signal(false),
            direct_ip: signal(String::new()),
            direct_pin: signal(String::new()),
            host_running: signal(false),
            host_status: signal(bridge.host_status()),
            local_lan_addrs: signal(if bridge.is_host_capable() {
                local_lan_ipv4s()
            } else {
                Vec::new()
            }),
            copied_lan: signal(false),
            copied_pin: signal(false),
            pin_revealed: signal(false),
            service_running: signal(bridge.is_windows_service_running()),
            vdd_installed: signal(bridge.is_windows_vdd_installed()),
            vdd_count: signal(bridge.active_windows_vdd_count()),
            config_data: Rc::new(RefCell::new(cfg)),
            config_rev: signal(0),
            dark_mode,
            language,
        };

        // Initial background refreshes
        if state.is_signed_in() {
            state.refresh_devices();
        }
        state.scan_lan();

        // Desktop-only periodic host status poll
        if state.bridge.is_host_capable() {
            let st = state.clone();
            set_interval(Duration::from_secs(2), move || {
                let status = st.bridge.host_status();
                let running = matches!(status, HostStatus::Running { .. });
                st.host_status.set(status);
                st.host_running.set(running);
            });
        }

        // Handle desktop CLI startup auto-connect (`--connect-lan` / `--connect-relay`)
        if let Some(auto) = state.bridge.initial_auto_connect() {
            state.apply_auto_connect(auto);
        }

        state
    }

    pub fn get_config(&self) -> AppConfig {
        let _ = self.config_rev.get();
        self.config_data.borrow().clone()
    }

    pub fn get_config_untracked(&self) -> AppConfig {
        self.config_data.borrow().clone()
    }

    pub fn set_config(&self, cfg: AppConfig) {
        *self.config_data.borrow_mut() = cfg;
        self.config_rev.update(|v| *v = v.wrapping_add(1));
    }

    pub fn update_config(&self, f: impl FnOnce(&mut AppConfig)) {
        f(&mut self.config_data.borrow_mut());
        self.config_rev.update(|v| *v = v.wrapping_add(1));
    }

    pub fn tr(&self) -> Tr {
        Tr(self.language.get())
    }

    pub fn is_signed_in(&self) -> bool {
        let _ = self.config_rev.get();
        self.config_data.borrow().auth_token.is_some()
    }

    pub fn is_host_capable(&self) -> bool {
        self.bridge.is_host_capable()
    }

    pub fn dismiss_pin_prompt(&self) -> bool {
        let cb = self.pin_prompt_dismisser.borrow().clone();
        cb.is_some_and(|f| f())
    }

    pub fn apply_auto_connect(&self, auto: AutoConnectRequest) {
        self.show_login.set(false);
        self.settings_open.set(false);
        match auto {
            AutoConnectRequest::Lan { ip, port, pin } => {
                self.connect_lan(ip, port, pin, None);
            }
            AutoConnectRequest::Relay { device_id } => {
                self.connect_relay(device_id.clone(), device_id, String::new());
            }
        }
    }

    pub fn save_config(&self) {
        let cfg = self.get_config_untracked();
        let path = self.config_path.get_untracked();
        if let Err(e) = cfg.save(&path) {
            warn!(error = %e, path = %path.display(), "failed to save config");
            self.show_toast(format!("保存配置失败：{e}"));
        }
    }

    pub fn show_toast(&self, msg: impl Into<String>) {
        let text = msg.into();
        self.toast.set(Some(text.clone()));
        let toast = self.toast;
        self.app_owner.run(|| {
            spawn(async move {
                timer(Duration::from_secs(4)).await;
                if toast.get_untracked().as_deref() == Some(text.as_str()) {
                    toast.set(None);
                }
            });
        });
    }

    pub fn toggle_dark_mode(&self) {
        let next = !self.dark_mode.get_untracked();
        self.dark_mode.set(next);
        self.update_config(|c| c.dark_mode = next);
        self.save_config();
    }

    pub fn toggle_language(&self) {
        let next = match self.language.get_untracked() {
            UiLanguage::Zh => UiLanguage::En,
            UiLanguage::En => UiLanguage::Zh,
        };
        self.language.set(next);
        self.update_config(|c| c.language = next);
        self.save_config();
    }

    pub fn cycle_codec_preference(&self) {
        self.update_config(|c| c.codec_preference = c.codec_preference.next());
        self.save_config();
    }

    pub fn has_unsaved_settings(&self) -> bool {
        let cfg = self.get_config();
        let name = self.device_name_input.get();
        let pin = self.lan_pin_input.get();
        let server = self.server_input.get();
        let proxy = self.proxy_input.get();
        let sni = self.tls_sni_input.get();
        let cert_pin = self.tls_pin_input.get();
        let insecure = self.tls_insecure_input.get();
        let saved_pin = cfg.direct_token.as_deref().unwrap_or("");
        let saved_proxy = cfg.http_proxy.as_deref().unwrap_or("");
        let saved_sni = cfg.tls_sni_override.as_deref().unwrap_or("");
        let saved_cert_pin = cfg.tls_cert_sha256.as_deref().unwrap_or("");
        name.trim() != cfg.device_name.trim()
            || pin.trim() != saved_pin.trim()
            || server.trim() != cfg.server_host.trim()
            || proxy.trim() != saved_proxy.trim()
            || sni.trim() != saved_sni.trim()
            || cert_pin.trim() != saved_cert_pin.trim()
            || insecure != cfg.tls_insecure_skip_verify
    }

    pub fn set_lan_pin(&self, pin: String) {
        let trimmed = pin.trim().to_string();
        self.lan_pin_input.set(trimmed.clone());
        self.update_config(|c| {
            c.direct_token = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.clone())
            };
        });
        self.save_config();
        if self.is_host_capable() && self.host_running.get_untracked() {
            if self.service_running.get_untracked() {
                let _ = self.bridge.reload_windows_service();
            } else {
                let cfg = self.get_config_untracked();
                let _ = self.bridge.start_host(&cfg);
            }
        }
    }

    pub fn generate_random_lan_pin(&self) -> String {
        let pin = random_6_digit_pin();
        self.set_lan_pin(pin.clone());
        self.pin_revealed.set(true);
        pin
    }

    pub fn save_settings_inputs(&self) {
        let name = self.device_name_input.get_untracked().trim().to_string();
        let pin = self.lan_pin_input.get_untracked().trim().to_string();
        let server = self.server_input.get_untracked().trim().to_string();
        let proxy = self.proxy_input.get_untracked().trim().to_string();
        let sni = self.tls_sni_input.get_untracked().trim().to_string();
        let cert_pin = self.tls_pin_input.get_untracked().trim().to_string();
        let insecure = self.tls_insecure_input.get_untracked();

        if !cert_pin.is_empty() {
            if let Err(e) = relaydesk_core::transport::ws_client::parse_sha256_pin(&cert_pin) {
                self.show_toast(e.to_string());
                return;
            }
        }

        self.update_config(|c| {
            if !name.is_empty() {
                c.device_name = name;
            }
            c.direct_token = if pin.is_empty() { None } else { Some(pin) };
            if !server.is_empty() {
                if let Some((norm_host, tls)) = ServerEndpoint::parse_user_input(&server) {
                    c.server_host = norm_host;
                    c.use_tls = tls;
                } else {
                    c.server_host = server;
                }
            }
            c.http_proxy = if proxy.is_empty() { None } else { Some(proxy) };
            c.tls_sni_override = if sni.is_empty() { None } else { Some(sni) };
            c.tls_cert_sha256 = if cert_pin.is_empty() {
                None
            } else {
                Some(cert_pin)
            };
            c.tls_insecure_skip_verify = insecure;
        });
        self.save_config();

        if self.is_host_capable() && self.host_running.get_untracked() {
            if self.service_running.get_untracked() {
                let _ = self.bridge.reload_windows_service();
            } else {
                let cfg = self.get_config_untracked();
                let _ = self.bridge.start_host(&cfg);
            }
        }
        let tr = Tr(self.language.get_untracked());
        self.show_toast(tr.pick("设置已保存", "Settings saved"));
    }

    pub fn sign_in(&self) {
        let server = self.server_input.get_untracked().trim().to_string();
        let user = self.username_input.get_untracked().trim().to_string();
        let pass = self.password_input.get_untracked();
        let proxy = self.proxy_input.get_untracked().trim().to_string();
        let sni = self.tls_sni_input.get_untracked().trim().to_string();
        let cert_pin = self.tls_pin_input.get_untracked().trim().to_string();
        let insecure = self.tls_insecure_input.get_untracked();
        let tr = Tr(self.language.get_untracked());

        if server.is_empty() || user.is_empty() || pass.is_empty() {
            self.login_error.set(Some(
                tr.pick("请填写服务器地址、用户名和密码", "Please enter server, username, and password")
                    .to_string(),
            ));
            return;
        }
        if !cert_pin.is_empty() {
            if let Err(e) = relaydesk_core::transport::ws_client::parse_sha256_pin(&cert_pin) {
                self.login_error.set(Some(e.to_string()));
                return;
            }
        }

        let proxy_opt = if proxy.is_empty() { None } else { Some(proxy) };
        let sni_opt = if sni.is_empty() { None } else { Some(sni) };
        let cert_pin_opt = if cert_pin.is_empty() {
            None
        } else {
            Some(cert_pin)
        };
        let Some((norm_host, use_tls)) = ServerEndpoint::parse_user_input(&server) else {
            self.login_error.set(Some("无效的服务器地址".to_string()));
            return;
        };
        let endpoint = ServerEndpoint {
            host: norm_host.clone(),
            use_tls,
            http_proxy: proxy_opt.clone(),
            tls_sni_override: sni_opt.clone(),
            tls_cert_sha256: cert_pin_opt.clone(),
            tls_insecure_skip_verify: insecure,
        };

        self.signing_in.set(true);
        self.login_error.set(None);
        let st = self.clone();

        self.app_owner.run(|| {
            spawn(async move {
                let res: anyhow::Result<String> = async {
                    let api = RelayApiClient::new(endpoint)?;
                    let resp = api.login(&user, &pass).await?;
                    Ok(resp.token)
                }
                .await;

                st.signing_in.set(false);
                match res {
                    Ok(token) => {
                        st.update_config(|c| {
                            c.server_host = norm_host;
                            c.use_tls = use_tls;
                            c.username = user;
                            c.auth_token = Some(token);
                            c.http_proxy = proxy_opt;
                            c.tls_sni_override = sni_opt;
                            c.tls_cert_sha256 = cert_pin_opt;
                            c.tls_insecure_skip_verify = insecure;
                        });
                        st.password_input.set(String::new());
                        st.show_login.set(false);
                        st.save_config();
                        st.refresh_devices();
                        if st.is_host_capable() && st.host_running.get_untracked() {
                            let cfg = st.get_config_untracked();
                            let _ = st.bridge.start_host(&cfg);
                        }
                    }
                    Err(e) => {
                        st.login_error.set(Some(e.to_string()));
                    }
                }
            });
        });
    }

    pub fn sign_out(&self) {
        self.update_config(|c| c.auth_token = None);
        self.devices.set(Vec::new());
        self.show_login.set(false);
        self.save_config();
        if self.is_host_capable() && self.host_running.get_untracked() {
            let cfg = self.get_config_untracked();
            let _ = self.bridge.start_host(&cfg);
        }
        let tr = Tr(self.language.get_untracked());
        self.show_toast(tr.pick("已退出中继账号", "Signed out of relay server"));
    }

    pub fn refresh_devices(&self) {
        let cfg = self.get_config_untracked();
        let (Some(token), Some(endpoint)) = (cfg.auth_token.clone(), cfg.server_endpoint()) else {
            return;
        };
        self.devices_loading.set(true);
        let st = self.clone();
        self.app_owner.run(|| {
            spawn(async move {
                let res: anyhow::Result<Vec<DeviceInfo>> = async {
                    let api = RelayApiClient::new(endpoint)?;
                    api.list_devices(&token).await
                }
                .await;
                st.devices_loading.set(false);
                match res {
                    Ok(list) => st.devices.set(list),
                    Err(e) => {
                        warn!(error = %e, "failed to refresh devices");
                        st.show_toast(format!("刷新设备失败：{e}"));
                    }
                }
            });
        });
    }

    pub fn scan_lan(&self) {
        if self.lan_scanning.get_untracked() {
            return;
        }
        self.lan_scanning.set(true);
        let st = self.clone();
        let self_id = self.get_config_untracked().device_id;
        self.app_owner.run(|| {
            spawn(async move {
                let peers = scan_lan_peers(&self_id, Duration::from_millis(1200))
                    .await
                    .unwrap_or_default();
                st.lan_peers.set(peers);
                st.lan_scanning.set(false);
            });
        });
    }

    pub fn toggle_host(&self, enable: bool) {
        if !self.is_host_capable() {
            return;
        }
        if enable {
            // For LAN-only users enabling remote control for the first time with no PIN yet,
            // auto-generate a ready-to-use 6-digit PIN so peers can connect immediately.
            let mut auto_pin: Option<String> = None;
            if !self.is_signed_in() {
                let has_pin = self
                    .get_config_untracked()
                    .direct_token
                    .as_deref()
                    .is_some_and(|t| !t.trim().is_empty());
                if !has_pin {
                    auto_pin = Some(self.generate_random_lan_pin());
                }
            }
            let cfg = self.get_config_untracked();
            match self.bridge.start_host(&cfg) {
                Ok(()) => {
                    self.host_running.set(true);
                    self.host_status.set(self.bridge.host_status());
                    self.local_lan_addrs.set(local_lan_ipv4s());
                    if let Some(pin) = auto_pin {
                        let tr = Tr(self.language.get_untracked());
                        self.show_toast(if tr.is_zh() {
                            format!("已开启远程控制，局域网访问 PIN：{pin}")
                        } else {
                            format!("Remote control enabled · LAN PIN: {pin}")
                        });
                    }
                }
                Err(e) => {
                    self.show_toast(format!("启动被控端失败：{e}"));
                }
            }
        } else {
            self.bridge.stop_host();
            self.host_running.set(false);
            self.host_status.set(HostStatus::Stopped);
        }
    }

    pub fn refresh_windows_admin_status(&self) {
        if let Some(svc_cfg) = self.bridge.running_windows_service_config_path() {
            if svc_cfg != self.config_path.get_untracked() {
                self.config_path.set(svc_cfg.clone());
                self.set_config(AppConfig::load_or_default(&svc_cfg));
            }
        }
        self.service_running
            .set(self.bridge.is_windows_service_running());
        self.vdd_installed
            .set(self.bridge.is_windows_vdd_installed());
        self.vdd_count.set(self.bridge.active_windows_vdd_count());
    }

    pub fn connect_relay(&self, device_id: String, name: String, os: String) {
        let key = format!("relay:{device_id}");
        if let Some(existing) = self
            .sessions
            .get_untracked()
            .iter()
            .find(|s| s.target_key == key)
        {
            self.active_tab.set(Some(existing.id));
            return;
        }
        let cfg = self.get_config_untracked();
        let (Some(token), Some(endpoint)) = (cfg.auth_token.clone(), cfg.server_endpoint()) else {
            self.show_toast("请先登录中继服务器");
            return;
        };

        self.update_config(|c| {
            c.record_connection(
                key.clone(),
                name.clone(),
                os.clone(),
                SavedDeviceKind::Relay {
                    device_id: device_id.clone(),
                },
            );
        });
        self.save_config();

        let target = ConnectTarget::Relay {
            endpoint,
            auth_token: token,
            target_device_id: device_id,
        };
        self.spawn_session(key, name, os, target, cfg.codec_preference, None);
    }

    pub fn connect_lan(&self, ip: String, port: u16, pin: String, display_name: Option<String>) {
        let key = format!("lan:{ip}:{port}");
        if let Some(existing) = self
            .sessions
            .get_untracked()
            .iter()
            .find(|s| s.target_key == key)
        {
            self.active_tab.set(Some(existing.id));
            return;
        }
        let title = display_name.unwrap_or_else(|| format!("{ip}:{port}"));
        let cfg = self.get_config_untracked();
        if !pin.is_empty() {
            self.remembered_lan_pins
                .borrow_mut()
                .insert(key.clone(), pin.clone());
        }
        self.update_config(|c| {
            c.record_connection(
                key.clone(),
                title.clone(),
                String::new(),
                SavedDeviceKind::DirectLan {
                    ip: ip.clone(),
                    port,
                    pin: pin.clone(),
                },
            );
        });
        self.save_config();

        let target = ConnectTarget::DirectLan {
            ip,
            port,
            direct_token: pin,
        };
        self.spawn_session(
            key.clone(),
            title,
            String::new(),
            target,
            cfg.codec_preference,
            Some(key),
        );
    }

    pub fn connect_direct_form(&self) {
        let raw = self.direct_ip.get_untracked().trim().to_string();
        let pin = self.direct_pin.get_untracked().trim().to_string();
        if raw.is_empty() {
            return;
        }
        let (ip, port) = match raw.rsplit_once(':') {
            Some((h, p)) => (h.trim().to_string(), p.trim().parse::<u16>().unwrap_or(21121)),
            None => (raw, 21121),
        };
        self.direct_open.set(false);
        self.connect_lan(ip, port, pin, None);
    }

    fn spawn_session(
        &self,
        target_key: String,
        title: String,
        os: String,
        target: ConnectTarget,
        codec_pref: CodecPreference,
        lan_pin_key: Option<String>,
    ) {
        let id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
        let (handle, mut event_rx, driver_fut) =
            ViewerSession::prepare_managed(target, codec_pref);
        let video_hub = Arc::new(VideoFrameHub::new());
        video_hub.set_mobile_cursor_dot(crate::theme::is_mobile());

        // Always allocate `SessionTab` signals and spawn its event pump under `app_owner`,
        // NOT the caller's transient `when(...)`/`dynamic(...)` owner (e.g. `dashboard_view` or
        // the collapsible LAN direct bar), which is immediately disposed when `active_tab` switches.
        let tab = self.app_owner.run(|| SessionTab {
            id,
            target_key: target_key.clone(),
            title: signal(title),
            remote_os: signal(os),
            handle: handle.clone(),
            video_hub: Arc::clone(&video_hub),
            connected: signal(false),
            transport: signal(None),
            decoder_backend: signal(String::new()),
            remote_size: signal((0, 0)),
            fps: signal(0.0),
            rtt_ms: signal(0),
            kbps: signal(0),
            reconnecting: signal(None),
            disconnected: signal(None),
            notice: signal(None),
            displays: signal(Vec::new()),
            active_display: signal(0),
            modes: signal(Vec::new()),
            is_headless: signal(false),
            initial_res: signal(None),
            auto_res_tried: signal(false),
            scale_mode: signal(ScaleMode::Fit),
            quality_preset: signal(QualityPreset::AutoAbr),
            show_conn_info: signal(false),
            show_res_menu: signal(false),
            show_shortcuts: signal(false),
            show_files: signal(false),
            show_tunnels: signal(false),
            terminal_mode: signal(TerminalMode::Closed),
            toolbar_collapsed: signal(false),
            fullscreen: signal(false),
            key_grab_enabled: signal(false),
            zoom: signal(1.0),
            pan_x: signal(0.0),
            pan_y: signal(0.0),
            mobile_input_active: signal(false),
            mobile_keys_fn: signal(false),
            mobile_show_virtual_mouse: signal(true),
            mobile_show_lr_buttons: signal(false),
            mobile_gesture_help: signal(false),
            mobile_toolbar_expanded: signal(true),
            mobile_more_menu: signal(false),
            mobile_wheel_offset_y: signal(0.0),
            virtual_ctrl: signal(false),
            virtual_alt: signal(false),
            virtual_shift: signal(false),
            virtual_meta: signal(false),
            canvas_bounds: signal((1280.0, 720.0)),
            has_remote_cursor: signal(false),
            last_local_mouse_at: Rc::new(Cell::new(None)),
            desktop_mouse_up_hook: Rc::new(RefCell::new(None)),
            remote_path: signal(String::new()),
            remote_parent: signal(None),
            remote_entries: signal(Vec::new()),
            files_loading: signal(false),
            files_error: signal(None),
            transfers: signal(Vec::new()),
            conflict_policy: signal(FileConflictPolicy::Rename),
            local_download_dir: signal(default_downloads_dir()),
            mkdir_text: signal(String::new()),
            renaming_path: signal(None),
            rename_text: signal(String::new()),
            staged_temp_uploads: Rc::new(RefCell::new(HashMap::new())),
            term_id: signal(0),
            term_ref: component_ref(),
            term_open_sent: signal(false),
            term_exit_msg: signal(None),
            term_cols: signal(if crate::theme::is_mobile() { 48 } else { 100 }),
            term_rows: signal(24),
            term_pending: Rc::new(RefCell::new(Vec::new())),
            term_history: Rc::new(RefCell::new(Vec::new())),
            tunnels: signal(Vec::new()),
            tunnel_local_port: signal("18080".to_string()),
            tunnel_target_host: signal("127.0.0.1".to_string()),
            tunnel_target_port: signal("8080".to_string()),
        });

        self.sessions.update(|list| list.push(tab.clone()));
        self.active_tab.set(Some(id));

        let st = self.clone();
        let tab_ev = tab.clone();
        self.app_owner.run(|| {
            spawn(async move {
                // Inside `nsh_core::spawn`, NSH has entered its multi-threaded Tokio runtime,
                // so spawning the viewer network/decode driver here never panics when triggered
                // from synchronous UI `on_press` handlers or `AppState::init`.
                tokio::spawn(driver_fut);
                while let Some(ev) = event_rx.recv().await {
                match ev {
                    ViewerEvent::Connected {
                        transport,
                        hostname,
                        os,
                        width,
                        height,
                        decoder_backend,
                    } => {
                        tab_ev.connected.set(true);
                        tab_ev.transport.set(Some(transport));
                        tab_ev.decoder_backend.set(decoder_backend.to_string());
                        if !hostname.is_empty() {
                            tab_ev.title.set(hostname.clone());
                        }
                        if !os.is_empty() {
                            tab_ev.remote_os.set(os.clone());
                        }
                        tab_ev.remote_size.set((width, height));
                        if tab_ev.initial_res.get_untracked().is_none() && width > 0 && height > 0 {
                            tab_ev.initial_res.set(Some((width, height)));
                        }
                        tab_ev.reconnecting.set(None);
                        tab_ev.disconnected.set(None);
                        if tab_ev.terminal_mode.get_untracked() != TerminalMode::Closed
                            && !tab_ev.term_open_sent.get_untracked()
                        {
                            let c = tab_ev.term_cols.get_untracked();
                            let r = tab_ev.term_rows.get_untracked();
                            tab_ev.open_or_restart_terminal(c, r);
                        }
                        info!(session = id, %hostname, width, height, "viewer connected");
                    }
                    ViewerEvent::Frame(bgra) => {
                        let (w, h) = (bgra.width, bgra.height);
                        if tab_ev.remote_size.get_untracked() != (w, h) {
                            tab_ev.remote_size.set((w, h));
                        }
                        tab_ev.video_hub.push_frame(bgra);
                    }
                    ViewerEvent::CursorShape {
                        width,
                        height,
                        hotspot_x,
                        hotspot_y,
                        bgra,
                    } => {
                        tab_ev.video_hub.set_cursor_shape(
                            width,
                            height,
                            hotspot_x.max(0) as u32,
                            hotspot_y.max(0) as u32,
                            bgra,
                        );
                        if !tab_ev.has_remote_cursor.get_untracked() {
                            tab_ev.has_remote_cursor.set(true);
                        }
                    }
                    ViewerEvent::CursorPos {
                        x_norm,
                        y_norm,
                        visible,
                    } => {
                        // On mobile Mouse Mode, the local touch gesture engine owns the pointer.
                        // On desktop, suppress delayed remote cursor echoes for 150ms after local
                        // mouse movement so the rendered remote cursor stays locked at 0ms latency
                        // with zero backward snap/ghosting.
                        if !crate::theme::is_mobile() {
                            let recently_moved = tab_ev
                                .last_local_mouse_at
                                .get()
                                .is_some_and(|t| t.elapsed() < Duration::from_millis(150));
                            if !recently_moved {
                                tab_ev.video_hub.set_cursor_pos(x_norm, y_norm, visible);
                            }
                        }
                    }
                    ViewerEvent::Displays {
                        displays,
                        active_index,
                        modes,
                        is_headless,
                    } => {
                        tab_ev.displays.set(displays);
                        tab_ev.active_display.set(active_index);
                        tab_ev.modes.set(modes.clone());
                        tab_ev.is_headless.set(is_headless);

                        // Auto-upgrade tiny headless resolution on high-res viewers once per session.
                        if is_headless && !tab_ev.auto_res_tried.get_untracked() {
                            let (rw, rh) = tab_ev.remote_size.get_untracked();
                            let (cw, ch) = tab_ev.canvas_bounds.get_untracked();
                            let scale = pixel_ratio().max(1.0);
                            let target_w = (cw * scale).round() as u32;
                            let target_h = (ch * scale).round() as u32;
                            if rw > 0 && rw <= 1280 && rh <= 800 && target_w >= 1440 {
                                tab_ev.auto_res_tried.set(true);
                                if let Some(best) = choose_best_resolution(&modes, target_w, target_h) {
                                    if best.width > rw || best.height > rh {
                                        tab_ev.handle.set_resolution(best.width, best.height);
                                    }
                                }
                            }
                        }
                    }
                    ViewerEvent::ResolutionChanged {
                        ok,
                        width,
                        height,
                        error,
                    } => {
                        if ok {
                            tab_ev.remote_size.set((width, height));
                            tab_ev
                                .notice
                                .set(Some(format!("分辨率已切换至 {width}×{height}")));
                        } else if let Some(err) = error {
                            tab_ev.notice.set(Some(format!("切换分辨率失败：{err}")));
                        }
                    }
                    ViewerEvent::Clipboard(text) => {
                        // Sync remote clipboard text directly into NSH's cross-platform clipboard (works on Android too!).
                        let _ = set_clipboard_text(text);
                    }
                    ViewerEvent::FileList {
                        path,
                        parent,
                        entries,
                        error,
                    } => {
                        tab_ev.files_loading.set(false);
                        tab_ev.remote_path.set(path);
                        tab_ev.remote_parent.set(parent);
                        tab_ev.remote_entries.set(entries);
                        tab_ev.files_error.set(error);
                    }
                    ViewerEvent::TransferProgress {
                        id: tid,
                        name,
                        done_bytes,
                        total_bytes,
                        is_upload,
                    } => {
                        tab_ev.transfers.update(|list| {
                            if let Some(item) = list.iter_mut().find(|t| t.id == tid) {
                                item.done_bytes = done_bytes;
                                item.total_bytes = total_bytes;
                            } else {
                                list.insert(
                                    0,
                                    TransferItem {
                                        id: tid,
                                        name,
                                        done_bytes,
                                        total_bytes,
                                        is_upload,
                                        finished: None,
                                    },
                                );
                                list.truncate(20);
                            }
                        });
                    }
                    ViewerEvent::TransferFinished {
                        id: tid,
                        name,
                        ok,
                        detail,
                        is_upload,
                    } => {
                        tab_ev.transfers.update(|list| {
                            if let Some(item) = list.iter_mut().find(|t| t.id == tid) {
                                item.finished = Some((ok, detail.clone()));
                                if ok {
                                    item.done_bytes = item.total_bytes;
                                }
                            } else {
                                list.insert(
                                    0,
                                    TransferItem {
                                        id: tid,
                                        name: name.clone(),
                                        done_bytes: if ok { 1 } else { 0 },
                                        total_bytes: 1,
                                        is_upload,
                                        finished: Some((ok, detail.clone())),
                                    },
                                );
                                list.truncate(20);
                            }
                        });
                        if is_upload {
                            tab_ev.take_and_remove_temp_upload(&name);
                            if ok && tab_ev.show_files.get_untracked() {
                                tab_ev
                                    .handle
                                    .list_files(tab_ev.remote_path.get_untracked());
                            }
                        } else {
                            let msg = if ok {
                                format!("下载完成：{name} ({detail})")
                            } else {
                                format!("下载失败：{name} ({detail})")
                            };
                            tab_ev.notice.set(Some(msg));
                        }
                    }
                    ViewerEvent::TerminalOutput { id: tid, data } => {
                        if tid == tab_ev.term_id.get_untracked() {
                            tab_ev.push_terminal_output(data);
                        }
                    }
                    ViewerEvent::TerminalClosed {
                        id: tid,
                        exit_code,
                        error,
                    } => {
                        if tid == tab_ev.term_id.get_untracked() {
                            tab_ev.term_open_sent.set(false);
                            let msg = match (exit_code, error) {
                                (_, Some(err)) => format!("终端启动失败：{err}"),
                                (Some(code), None) => format!("终端已退出 (exit {code})"),
                                (None, None) => "终端会话已结束".to_string(),
                            };
                            tab_ev.term_exit_msg.set(Some(msg));
                        }
                    }
                    ViewerEvent::TunnelsUpdated(rules) => {
                        tab_ev.tunnels.set(rules);
                    }
                    ViewerEvent::Notice(msg) => {
                        tab_ev.notice.set(Some(msg));
                    }
                    ViewerEvent::DecoderChanged(label) => {
                        tab_ev.decoder_backend.set(label.to_string());
                    }
                    ViewerEvent::Stats { fps, rtt_ms, kbps } => {
                        tab_ev.fps.set(fps);
                        tab_ev.rtt_ms.set(rtt_ms);
                        tab_ev.kbps.set(kbps);
                    }
                    ViewerEvent::Reconnecting {
                        attempt,
                        delay_secs,
                        reason,
                    } => {
                        tab_ev.connected.set(false);
                        tab_ev.has_remote_cursor.set(false);
                        tab_ev.term_open_sent.set(false);
                        tab_ev.reconnecting.set(Some((attempt, delay_secs, reason)));
                    }
                    ViewerEvent::Disconnected(reason) => {
                        tab_ev.connected.set(false);
                        tab_ev.reconnecting.set(None);
                        tab_ev.disconnected.set(Some(reason.clone()));
                        if crate::theme::is_mobile() {
                            crate::mobile_controls::clear_mobile_overlays_on_disconnect(&tab_ev);
                        }
                        tab_ev.cleanup_all_temp_uploads();
                        if let Some(pk) = &lan_pin_key {
                            if reason.contains("PIN") {
                                st.remembered_lan_pins.borrow_mut().remove(pk);
                            }
                        }
                        break;
                    }
                }
            }
            });
        });
    }

    pub fn close_session(&self, id: u64) {
        let mut to_close = None;
        self.sessions.update(|list| {
            if let Some(pos) = list.iter().position(|s| s.id == id) {
                to_close = Some(list.remove(pos));
            }
        });
        if let Some(tab) = to_close {
            tab.close_and_disconnect();
        }
        if self.active_tab.get_untracked() == Some(id) {
            let next = self.sessions.get_untracked().last().map(|s| s.id);
            self.active_tab.set(next);
        }
    }

    pub fn shutdown_all(&self) {
        self.bridge.set_key_grab(None);
        let all = self.sessions.get_untracked();
        for s in all {
            s.close_and_disconnect();
        }
        self.sessions.set(Vec::new());
        if self.is_host_capable() {
            self.bridge.stop_host();
        }
    }
}

/// Remove a staged mobile upload file and its unique parent directory inside `relaydesk-upload`.
pub fn remove_temp_upload(path: &Path) {
    let _ = std::fs::remove_file(path);
    if let Some(parent) = path.parent() {
        let inside_staging = parent
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|n| n == "relaydesk-upload");
        if inside_staging {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

pub fn remove_temp_upload_async(path: PathBuf) {
    remove_temp_uploads_async(vec![path]);
}

fn remove_temp_uploads_async(paths: Vec<PathBuf>) {
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        let _ = rt.spawn_blocking(move || {
            for p in paths {
                remove_temp_upload(&p);
            }
        });
    } else {
        let _ = std::thread::spawn(move || {
            for p in paths {
                remove_temp_upload(&p);
            }
        });
    }
}

/// Generate a uniform 6-digit PIN (`100000..=999999`) from OS CSPRNG (`Uuid::new_v4`)
/// using rejection sampling to avoid modulo bias.
pub(crate) fn random_6_digit_pin() -> String {
    const RANGE: u32 = 900_000;
    const LIMIT: u32 = (u32::MAX / RANGE) * RANGE;
    loop {
        let bytes = *uuid::Uuid::new_v4().as_bytes();
        let n = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if n < LIMIT {
            return format!("{:06}", 100_000 + (n % RANGE));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_lan_pin_is_six_digits_and_varies() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..32 {
            let pin = random_6_digit_pin();
            assert_eq!(pin.len(), 6);
            assert!(pin.bytes().all(|b| b.is_ascii_digit()));
            let num: u32 = pin.parse().expect("numeric PIN");
            assert!((100_000..=999_999).contains(&num));
            seen.insert(pin);
        }
        assert!(seen.len() > 25, "CSPRNG PINs should be well distributed");
    }
}
