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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    pub closing: Arc<AtomicBool>,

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
            truncate_terminal_history(&mut hist, MAX_TERM_HISTORY);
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
        self.register_temp_upload_if_enqueued(true, remote_name, path);
    }

    /// Record `path` ONLY when `upload_path` succeeded (`enqueued == true`). When `false`,
    /// delete `path` directly instead of calling `take_and_remove_temp_upload` (`pop_front`),
    /// which would delete an unrelated in-flight upload sharing the same filename.
    pub fn register_temp_upload_if_enqueued(
        &self,
        enqueued: bool,
        remote_name: String,
        path: PathBuf,
    ) {
        let closing = self.closing.load(Ordering::Acquire);
        let mut map = self.staged_temp_uploads.borrow_mut();
        apply_temp_upload_enqueue(
            &mut map,
            closing,
            enqueued,
            remote_name,
            path,
            remove_temp_upload_async,
        );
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

    /// Clean all staged temp uploads and mark any in-flight transfers failed when the viewer
    /// drops its `FileTransferEngine` on reconnect or disconnect without sending `TransferFinished`.
    pub fn handle_reconnect_transfers(&self, reason: &str) {
        self.cleanup_all_temp_uploads();
        let detail = if reason.trim().is_empty() {
            "连接已中断".to_string()
        } else {
            format!("连接已中断 ({reason})")
        };
        self.transfers.update(|list| {
            fail_in_flight_transfers_list(list, &detail);
        });
    }

    pub fn close_and_disconnect(&self) {
        self.closing.store(true, Ordering::Release);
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

    /// True when any desktop overlay/drawer/popover, terminal Full, or disconnected/reconnecting
    /// state covers or interrupts the canvas.
    pub fn has_desktop_blocking_overlay(&self, settings_open: bool) -> bool {
        settings_open
            || self.show_files.get()
            || self.show_tunnels.get()
            || self.show_res_menu.get()
            || self.show_conn_info.get()
            || self.terminal_mode.get() == TerminalMode::Full
            || !self.connected.get()
            || self.reconnecting.get().is_some()
            || self.disconnected.get().is_some()
    }

    pub fn has_desktop_blocking_overlay_untracked(&self, settings_open: bool) -> bool {
        settings_open
            || self.show_files.get_untracked()
            || self.show_tunnels.get_untracked()
            || self.show_res_menu.get_untracked()
            || self.show_conn_info.get_untracked()
            || self.terminal_mode.get_untracked() == TerminalMode::Full
            || !self.connected.get_untracked()
            || self.reconnecting.get_untracked().is_some()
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
    pub pin_prompt_open: Signal<bool>,
    pub(crate) pin_prompt: crate::dashboard::PinPromptState,
    pub active_tab: Signal<Option<u64>>, // None = Devices dashboard
    pub sessions: Signal<Vec<SessionTab>>,
    pub toast: Signal<Option<String>>,
    toast_gen: Rc<Cell<u64>>,
    auth_gen: Rc<Cell<u64>>,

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
    pub copied_lan_gen: Rc<Cell<u64>>,
    pub copied_pin_gen: Rc<Cell<u64>>,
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
        let svc_cfg_path = bridge.running_windows_service_config_path();
        let initial_service_running =
            svc_cfg_path.is_some() || bridge.is_windows_service_running();
        let cfg_path = svc_cfg_path.unwrap_or_else(|| bridge.initial_config_path());
        let cfg = AppConfig::load_or_default(&cfg_path);
        let initial_host_status = bridge.host_status();
        let initial_host_running = matches!(initial_host_status, HostStatus::Running { .. });

        let app_owner = Owner::current();
        let dark_mode = signal(cfg.dark_mode);
        let language = signal(cfg.language);

        let pin_prompt_open = signal(false);
        let pin_prompt = crate::dashboard::PinPromptState::new(pin_prompt_open);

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
            pin_prompt_open,
            pin_prompt,
            active_tab: signal(None),
            sessions: signal(Vec::new()),
            toast: signal(None),
            toast_gen: Rc::new(Cell::new(0)),
            auth_gen: Rc::new(Cell::new(0)),
            search_query: signal(String::new()),
            devices: signal(Vec::new()),
            devices_loading: signal(false),
            lan_peers: signal(Vec::new()),
            lan_scanning: signal(false),
            remembered_lan_pins: Rc::new(RefCell::new(HashMap::new())),
            direct_open: signal(false),
            direct_ip: signal(String::new()),
            direct_pin: signal(String::new()),
            host_running: signal(initial_host_running),
            host_status: signal(initial_host_status),
            local_lan_addrs: signal(if bridge.is_host_capable() {
                local_lan_ipv4s()
            } else {
                Vec::new()
            }),
            copied_lan: signal(false),
            copied_pin: signal(false),
            copied_lan_gen: Rc::new(Cell::new(0)),
            copied_pin_gen: Rc::new(Cell::new(0)),
            pin_revealed: signal(false),
            service_running: signal(initial_service_running),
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

        // Desktop-only periodic host & Windows Service status poll
        if state.bridge.is_host_capable() {
            let st = state.clone();
            set_interval(Duration::from_secs(2), move || {
                let (status, svc_running, svc_cfg) = st.bridge.poll_host_state();
                if let Some(path) = svc_cfg {
                    if path != st.config_path.get_untracked() {
                        st.config_path.set(path.clone());
                        st.set_config(AppConfig::load_or_default(&path));
                    }
                }
                let running = matches!(status, HostStatus::Running { .. });
                st.service_running.set(svc_running);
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
        self.pin_prompt.dismiss()
    }

    pub fn apply_auto_connect(&self, auto: AutoConnectRequest) {
        self.show_login.set(false);
        self.settings_open.set(false);
        self.dismiss_pin_prompt();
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
        let latest_tok = self.bridge.latest_wayland_restore_token();
        {
            let mut cfg_mut = self.config_data.borrow_mut();
            merge_wayland_restore_token(&mut cfg_mut, latest_tok);
        }
        let cfg = self.get_config_untracked();
        let path = self.config_path.get_untracked();
        if let Err(e) = cfg.save(&path) {
            warn!(error = %e, path = %path.display(), "failed to save config");
            self.show_toast(format!("保存配置失败：{e}"));
        }
    }

    pub fn show_toast(&self, msg: impl Into<String>) {
        let text = msg.into();
        let seq = self.toast_gen.get().wrapping_add(1);
        self.toast_gen.set(seq);
        self.toast.set(Some(text));
        let toast = self.toast;
        let toast_gen = Rc::clone(&self.toast_gen);
        self.app_owner.run(|| {
            spawn(async move {
                timer(Duration::from_secs(4)).await;
                if toast_gen.get() == seq {
                    toast.set(None);
                }
            });
        });
    }

    /// Reload the active desktop host (Windows Service IPC or in-process host) after a config
    /// change, surfacing errors via toast instead of silently swallowing them.
    pub fn reload_running_host(&self) -> bool {
        if !self.is_host_capable() || !self.host_running.get_untracked() {
            return true;
        }
        let res = if self.service_running.get_untracked() {
            self.bridge.reload_windows_service()
        } else {
            let cfg = self.get_config_untracked();
            self.bridge.start_host(&cfg)
        };
        match res {
            Ok(()) => {
                self.host_status.set(self.bridge.host_status());
                true
            }
            Err(e) => {
                let tr = Tr(self.language.get_untracked());
                self.show_toast(if tr.is_zh() {
                    format!("重载被控端失败：{e}")
                } else {
                    format!("Failed to reload host: {e}")
                });
                false
            }
        }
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
            self.reload_running_host();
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
        let tr = Tr(self.language.get_untracked());

        if self.is_host_capable() && name.is_empty() {
            self.show_toast(tr.pick("设备名称不能为空", "Device name cannot be empty"));
            return;
        }
        let parsed_server = if server.is_empty() {
            self.show_toast(tr.pick("服务器地址不能为空", "Server address cannot be empty"));
            return;
        } else if let Some(pair) = ServerEndpoint::parse_user_input(&server) {
            pair
        } else {
            self.show_toast(tr.pick("无效的服务器地址", "Invalid server address"));
            return;
        };

        if !cert_pin.is_empty() {
            if let Err(e) = relaydesk_core::transport::ws_client::parse_sha256_pin(&cert_pin) {
                self.show_toast(e.to_string());
                return;
            }
        }

        let (norm_host, tls) = parsed_server;
        self.server_input.set(norm_host.clone());
        self.update_config(|c| {
            if !name.is_empty() {
                c.device_name = name;
            }
            c.direct_token = if pin.is_empty() { None } else { Some(pin) };
            c.server_host = norm_host;
            c.use_tls = tls;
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

        if self.reload_running_host() {
            self.show_toast(tr.pick("设置已保存", "Settings saved"));
        }
    }

    pub fn sign_in(&self) {
        if self.signing_in.get_untracked() {
            return;
        }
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
            self.login_error.set(Some(tr.pick("无效的服务器地址", "Invalid server address").to_string()));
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

        let start_gen = self.auth_gen.get();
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
                // Ignore completion if the user backed out to LAN or changed auth state meanwhile.
                if !st.show_login.get_untracked() || st.auth_gen.get() != start_gen {
                    return;
                }
                match res {
                    Ok(token) => {
                        st.auth_gen.set(st.auth_gen.get().wrapping_add(1));
                        st.server_input.set(norm_host.clone());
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
                        st.reload_running_host();
                    }
                    Err(e) => {
                        st.login_error.set(Some(e.to_string()));
                    }
                }
            });
        });
    }

    pub fn sign_out(&self) {
        self.auth_gen.set(self.auth_gen.get().wrapping_add(1));
        self.devices_loading.set(false);
        self.update_config(|c| c.auth_token = None);
        self.devices.set(Vec::new());
        self.show_login.set(false);
        self.save_config();
        self.reload_running_host();
        let tr = Tr(self.language.get_untracked());
        self.show_toast(tr.pick("已退出中继账号", "Signed out of relay server"));
    }

    pub fn refresh_devices(&self) {
        let cfg = self.get_config_untracked();
        let (Some(token), Some(endpoint)) = (cfg.auth_token.clone(), cfg.server_endpoint()) else {
            return;
        };
        let req_gen = self.auth_gen.get();
        self.devices_loading.set(true);
        let st = self.clone();
        self.app_owner.run(|| {
            spawn(async move {
                let res: anyhow::Result<Vec<DeviceInfo>> = async {
                    let api = RelayApiClient::new(endpoint)?;
                    api.list_devices(&token).await
                }
                .await;
                if st.auth_gen.get() != req_gen {
                    return;
                }
                st.devices_loading.set(false);
                match res {
                    Ok(list) => st.devices.set(list),
                    Err(e) if is_http_unauthorized_error(&e) => {
                        st.auth_gen.set(st.auth_gen.get().wrapping_add(1));
                        st.update_config(|c| c.auth_token = None);
                        st.devices.set(Vec::new());
                        st.save_config();
                        st.reload_running_host();
                        let tr = Tr(st.language.get_untracked());
                        st.show_toast(tr.pick(
                            "登录已过期，请重新登录中继服务器",
                            "Session expired, please sign in again",
                        ));
                    }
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
            if self.service_running.get_untracked() {
                let tr = Tr(self.language.get_untracked());
                self.show_toast(tr.pick(
                    "Windows 系统服务需在「设置 → 系统服务」中停止或卸载",
                    "Stop or uninstall the Windows Service in Settings",
                ));
                return;
            }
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
        let (ip, port) = match crate::bridge::parse_host_port(&raw, 21121) {
            Ok(pair) => pair,
            Err(_) => {
                let tr = Tr(self.language.get_untracked());
                self.show_toast(tr.pick(
                    "无效的地址或端口（IPv6 请使用 [::1]:21121）",
                    "Invalid host or port (use [::1]:21121 for IPv6)",
                ));
                return;
            }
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
            closing: Arc::new(AtomicBool::new(false)),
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
                        if tab_ev.terminal_mode.get_untracked() == TerminalMode::Full {
                            tab_ev.handle.set_stream_paused(true);
                        }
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
                                prune_transfers(list, 20);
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
                                prune_transfers(list, 20);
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
                        if !crate::theme::is_mobile() {
                            tab_ev.video_hub.set_cursor_pos(0.5, 0.5, false);
                        }
                        tab_ev.tunnels.set(Vec::new());
                        tab_ev.term_open_sent.set(false);
                        tab_ev.handle_reconnect_transfers(&reason);
                        tab_ev.reconnecting.set(Some((attempt, delay_secs, reason)));
                    }
                    ViewerEvent::Disconnected(reason) => {
                        tab_ev.connected.set(false);
                        tab_ev.has_remote_cursor.set(false);
                        if !crate::theme::is_mobile() {
                            tab_ev.video_hub.set_cursor_pos(0.5, 0.5, false);
                        }
                        tab_ev.tunnels.set(Vec::new());
                        tab_ev.reconnecting.set(None);
                        tab_ev.disconnected.set(Some(reason.clone()));
                        if crate::theme::is_mobile() {
                            crate::mobile_controls::clear_mobile_overlays_on_disconnect(&tab_ev);
                        }
                        tab_ev.handle_reconnect_transfers(&reason);
                        if let Some(pk) = &lan_pin_key {
                            if reason.contains("PIN") {
                                st.remembered_lan_pins.borrow_mut().remove(pk);
                                let mut cleared = false;
                                st.update_config(|c| {
                                    cleared = clear_saved_lan_pin(c, pk);
                                });
                                if cleared {
                                    st.save_config();
                                }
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

/// Merge the latest persisted Wayland Portal `restore_token` from the host backend into `cfg`
/// so GUI saves never clobber a freshly obtained token on disk.
pub(crate) fn merge_wayland_restore_token(cfg: &mut AppConfig, latest: Option<String>) {
    if let Some(tok) = latest.filter(|t| !t.is_empty()) {
        cfg.wayland_restore_token = Some(tok);
    }
}

/// Returns `true` when an API error chain indicates HTTP 401 Unauthorized (expired/revoked JWT).
pub(crate) fn is_http_unauthorized_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        let s = cause.to_string();
        s == "HTTP 401" || s.starts_with("HTTP 401:")
    })
}

/// Clear the stored plaintext LAN PIN for `key` in `saved_devices` after host PIN rejection.
pub(crate) fn clear_saved_lan_pin(cfg: &mut AppConfig, key: &str) -> bool {
    let mut changed = false;
    for dev in &mut cfg.saved_devices {
        if dev.key == key {
            if let SavedDeviceKind::DirectLan { pin, .. } = &mut dev.kind {
                if !pin.is_empty() {
                    pin.clear();
                    changed = true;
                }
            }
        }
    }
    changed
}

/// Record a staged upload path only when `enqueued && !closing`; otherwise remove only `path`.
pub(crate) fn apply_temp_upload_enqueue(
    map: &mut HashMap<String, VecDeque<PathBuf>>,
    closing: bool,
    enqueued: bool,
    remote_name: String,
    path: PathBuf,
    on_remove: impl FnOnce(PathBuf),
) {
    if closing || !enqueued {
        on_remove(path);
        return;
    }
    map.entry(remote_name).or_default().push_back(path);
}

/// Mark every in-flight transfer (`finished.is_none()`) as failed with `reason`.
pub(crate) fn fail_in_flight_transfers_list(list: &mut [TransferItem], reason: &str) -> usize {
    let mut updated = 0usize;
    for item in list.iter_mut() {
        if item.finished.is_none() {
            item.finished = Some((false, reason.to_string()));
            updated += 1;
        }
    }
    updated
}

/// Drain all staged upload paths and mark in-flight transfers failed on reconnect/disconnect.
#[cfg(test)]
pub(crate) fn reset_transfers_for_disconnect(
    staged: &mut HashMap<String, VecDeque<PathBuf>>,
    transfers: &mut [TransferItem],
    reason: &str,
) -> Vec<PathBuf> {
    let paths = staged.drain().flat_map(|(_, q)| q).collect();
    let detail = if reason.trim().is_empty() {
        "连接已中断".to_string()
    } else {
        format!("连接已中断 ({reason})")
    };
    fail_in_flight_transfers_list(transfers, &detail);
    paths
}

/// Cap transfer history to `max_len` by dropping the oldest finished items first, never evicting
/// active (`finished.is_none()`) transfers.
pub(crate) fn prune_transfers(list: &mut Vec<TransferItem>, max_len: usize) {
    while list.len() > max_len {
        if let Some(pos) = list.iter().rposition(|t| t.finished.is_some()) {
            list.remove(pos);
        } else {
            break;
        }
    }
}

/// Truncate buffered terminal output to at most `max_bytes` without slicing mid-UTF-8 character
/// or leaving an incomplete CSI (`ESC [`) / OSC (`ESC ]`) escape sequence at the front boundary.
pub(crate) fn truncate_terminal_history(hist: &mut Vec<u8>, max_bytes: usize) {
    if hist.len() <= max_bytes {
        return;
    }
    let mut drop_n = hist.len() - max_bytes;
    if let Some(rel_nl) = hist[drop_n..].iter().take(512).position(|&b| b == b'\n') {
        drop_n += rel_nl + 1;
    } else {
        while drop_n < hist.len() && (hist[drop_n] & 0xC0) == 0x80 {
            drop_n += 1;
        }
    }

    // If `drop_n` landed inside an ANSI CSI/OSC escape sequence started shortly before it,
    // advance past that sequence's terminator so replay never injects half an escape code.
    let lookback_start = drop_n.saturating_sub(64);
    if let Some(rel_esc) = hist[lookback_start..drop_n].iter().rposition(|&b| b == 0x1B) {
        let esc_idx = lookback_start + rel_esc;
        let body_start = esc_idx + 2;
        let scan_start = drop_n.max(body_start);
        if let Some(&intro) = hist.get(esc_idx + 1) {
            if intro == b'[' {
                // CSI ends on first final byte 0x40..=0x7E.
                let already_closed = body_start <= drop_n
                    && hist[body_start..drop_n]
                        .iter()
                        .any(|&b| (0x40..=0x7E).contains(&b));
                if !already_closed {
                    if scan_start >= hist.len() {
                        drop_n = hist.len();
                    } else if let Some(rel_end) = hist[scan_start..]
                        .iter()
                        .position(|&b| (0x40..=0x7E).contains(&b))
                    {
                        drop_n = scan_start + rel_end + 1;
                    } else {
                        drop_n = hist.len();
                    }
                }
            } else if intro == b']' {
                // OSC ends on BEL (0x07) or ST (`ESC \`).
                let mut closed = false;
                let mut i = body_start;
                while i < drop_n {
                    if hist[i] == 0x07
                        || (hist[i] == 0x1B && hist.get(i + 1) == Some(&b'\\'))
                    {
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    let mut j = scan_start;
                    let mut found_end = None;
                    while j < hist.len() {
                        if hist[j] == 0x07 {
                            found_end = Some(j + 1);
                            break;
                        }
                        if hist[j] == 0x1B && hist.get(j + 1) == Some(&b'\\') {
                            found_end = Some(j + 2);
                            break;
                        }
                        j += 1;
                    }
                    drop_n = found_end.unwrap_or(hist.len());
                }
            }
        }
    }

    hist.drain(..drop_n.min(hist.len()));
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

    #[test]
    fn merge_wayland_restore_token_preserves_backend_token() {
        let mut cfg = AppConfig::default();
        cfg.wayland_restore_token = None;
        merge_wayland_restore_token(&mut cfg, Some("tok-fresh".into()));
        assert_eq!(cfg.wayland_restore_token.as_deref(), Some("tok-fresh"));
        merge_wayland_restore_token(&mut cfg, None);
        assert_eq!(cfg.wayland_restore_token.as_deref(), Some("tok-fresh"));
    }

    #[test]
    fn detects_http_unauthorized_errors_in_chain() {
        let e1 = anyhow::anyhow!("HTTP 401").context("list_devices request failed");
        let e2 = anyhow::anyhow!("HTTP 401: token expired").context("list_devices request failed");
        let e3 = anyhow::anyhow!("HTTP 500: boom").context("list_devices request failed");
        assert!(is_http_unauthorized_error(&e1));
        assert!(is_http_unauthorized_error(&e2));
        assert!(!is_http_unauthorized_error(&e3));
    }

    #[test]
    fn clear_saved_lan_pin_clears_matching_entry_only() {
        let mut cfg = AppConfig::default();
        cfg.record_connection(
            "lan:1.2.3.4:21121".into(),
            "Host A".into(),
            "linux".into(),
            SavedDeviceKind::DirectLan {
                ip: "1.2.3.4".into(),
                port: 21121,
                pin: "123456".into(),
            },
        );
        cfg.record_connection(
            "lan:5.6.7.8:21121".into(),
            "Host B".into(),
            "linux".into(),
            SavedDeviceKind::DirectLan {
                ip: "5.6.7.8".into(),
                port: 21121,
                pin: "654321".into(),
            },
        );
        assert!(clear_saved_lan_pin(&mut cfg, "lan:1.2.3.4:21121"));
        assert!(!clear_saved_lan_pin(&mut cfg, "lan:1.2.3.4:21121"));
        let pin_a = match &cfg.saved_devices.iter().find(|d| d.key == "lan:1.2.3.4:21121").unwrap().kind {
            SavedDeviceKind::DirectLan { pin, .. } => pin.as_str(),
            _ => panic!("wrong kind"),
        };
        let pin_b = match &cfg.saved_devices.iter().find(|d| d.key == "lan:5.6.7.8:21121").unwrap().kind {
            SavedDeviceKind::DirectLan { pin, .. } => pin.as_str(),
            _ => panic!("wrong kind"),
        };
        assert_eq!(pin_a, "");
        assert_eq!(pin_b, "654321");
    }

    #[test]
    fn prune_transfers_keeps_all_active_items() {
        let mut list = Vec::new();
        for i in 0..2 {
            list.push(TransferItem {
                id: i,
                name: format!("active-{i}"),
                done_bytes: 5,
                total_bytes: 10,
                is_upload: true,
                finished: None,
            });
        }
        for i in 2..24 {
            list.push(TransferItem {
                id: i,
                name: format!("done-{i}"),
                done_bytes: 10,
                total_bytes: 10,
                is_upload: true,
                finished: Some((true, "ok".into())),
            });
        }
        prune_transfers(&mut list, 20);
        assert_eq!(list.len(), 20);
        assert!(list.iter().any(|t| t.id == 0));
        assert!(list.iter().any(|t| t.id == 1));
        assert!(!list.iter().any(|t| t.id == 23));
    }

    #[test]
    fn truncate_terminal_history_preserves_utf8_and_ansi_boundaries() {
        let s = "中".repeat(40);
        let mut buf = s.as_bytes().to_vec();
        truncate_terminal_history(&mut buf, 10);
        assert!(std::str::from_utf8(&buf).is_ok());

        let mut csi = b"AAAAAA\x1b[38;5;196mOK".to_vec();
        truncate_terminal_history(&mut csi, 7);
        assert_eq!(csi, b"OK");

        let mut osc = b"AAAA\x1b]0;title\x07OK".to_vec();
        truncate_terminal_history(&mut osc, 6);
        assert_eq!(osc, b"OK");

        // Regression: `drop_n` directly between `ESC` and `[` (CSI) or `]` (OSC) must not panic
        // or treat `[` (0x5B) as a CSI final byte.
        let mut split_csi = b"AAA\x1b[31mhello".to_vec();
        // len=13, max=9 => drop_n=4, landing right on `[` after `ESC` at index 3.
        truncate_terminal_history(&mut split_csi, 9);
        assert_eq!(split_csi, b"hello");

        let mut split_osc = b"AAA\x1b]0;title\x07hello".to_vec();
        // len=18, max=14 => drop_n=4, landing right on `]` after `ESC` at index 3.
        truncate_terminal_history(&mut split_osc, 14);
        assert_eq!(split_osc, b"hello");

        let mut trailing_csi = b"AAA\x1b[".to_vec();
        // len=5, max=1 => drop_n=4, landing on `[` with body_start == len.
        truncate_terminal_history(&mut trailing_csi, 1);
        assert!(trailing_csi.is_empty());
    }

    #[test]
    fn refresh_devices_discards_stale_response_after_sign_out_and_handles_401() {
        use nsh_core::element::Os;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;
        use std::sync::{Mutex, mpsc};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let _guard = crate::tests::test_config_lock();
        let dir = crate::tests::reset_isolated_test_config_dir("auth-race");

        let rt = tokio::runtime::Runtime::new().unwrap();
        let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
        let addr = listener.local_addr().unwrap();

        let (req1_seen_tx, req1_seen_rx) = mpsc::channel::<()>();
        let (req1_release_tx, req1_release_rx) = tokio::sync::oneshot::channel::<()>();
        let (req1_sent_tx, req1_sent_rx) = mpsc::channel::<()>();

        let srv_handle = std::thread::spawn(move || {
            rt.block_on(async move {
                // Request 1: held until after `sign_out()` completes, then replies 200 OK.
                let (mut sock1, _) = listener.accept().await.expect("accepts req1");
                let mut buf = [0u8; 1024];
                let _ = sock1.read(&mut buf).await;
                let _ = req1_seen_tx.send(());
                let _ = req1_release_rx.await;
                let body = r#"{"devices":[{"device_id":"d1","name":"GhostPC","os":"linux","online":true,"lan_addrs":[],"direct_port":21121}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock1.write_all(resp.as_bytes()).await;
                let _ = sock1.flush().await;
                let _ = req1_sent_tx.send(());

                // Request 2: replies HTTP 401 Unauthorized.
                let (mut sock2, _) = listener.accept().await.expect("accepts req2");
                let _ = sock2.read(&mut buf).await;
                let body2 = "expired";
                let resp2 = format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body2}",
                    body2.len()
                );
                let _ = sock2.write_all(resp2.as_bytes()).await;
                let _ = sock2.flush().await;
            });
        });

        let cfg_path = dir.join("config.json");
        let mut init_cfg = AppConfig::default();
        init_cfg.server_host = addr.to_string();
        init_cfg.use_tls = false;
        // Start signed out so `AppState::init()` does not issue an extra background request.
        init_cfg.auth_token = None;
        init_cfg.save(&cfg_path).unwrap();

        static OBS: Mutex<Option<(bool, usize, Option<String>)>> = Mutex::new(None);
        static TEST_PATH: Mutex<Option<String>> = Mutex::new(None);
        static SIGNED_OUT_TX: Mutex<Option<mpsc::Sender<()>>> = Mutex::new(None);

        let (signed_out_tx, signed_out_rx) = mpsc::channel::<()>();
        *OBS.lock().unwrap() = None;
        *TEST_PATH.lock().unwrap() = Some(cfg_path.display().to_string());
        *SIGNED_OUT_TX.lock().unwrap() = Some(signed_out_tx);

        #[component]
        fn AuthHarness() -> impl IntoElement {
            let st = AppState::init();
            let p = std::path::PathBuf::from(TEST_PATH.lock().unwrap().clone().unwrap());
            st.config_path.set(p.clone());
            st.set_config(AppConfig::load_or_default(&p));
            let st_obs = st.clone();
            effect(move || {
                let signed_in = st_obs.is_signed_in();
                let dev_len = st_obs.devices.get().len();
                let toast = st_obs.toast.get();
                *OBS.lock().unwrap() = Some((signed_in, dev_len, toast));
            });
            let st_stale = st.clone();
            let st_401 = st.clone();
            let st_toast = st.clone();
            view()
                .flex_1()
                .child(text(move || st_toast.toast.get().unwrap_or_default()))
                .child(
                    view()
                        .role(AccessibilityRole::Button)
                        .on_press(move |_: &PressEvent| {
                            st_stale.update_config(|c| c.auth_token = Some("tok-1".into()));
                            st_stale.refresh_devices();
                            st_stale.sign_out();
                            if let Some(tx) = SIGNED_OUT_TX.lock().unwrap().take() {
                                let _ = tx.send(());
                            }
                        })
                        .child(text("start-stale-refresh")),
                )
                .child(
                    view()
                        .role(AccessibilityRole::Button)
                        .on_press(move |_: &PressEvent| {
                            st_401.update_config(|c| c.auth_token = Some("expired".into()));
                            st_401.refresh_devices();
                        })
                        .child(text("reauth-401")),
                )
        }

        let mut cfg = EngineConfig::new(nsh_testing::windowed_root::<AuthHarness>());
        cfg.environment.os = Os::Linux;
        let mut app = Headless::start(cfg).expect("headless starts");
        app.wait_for("start-stale-refresh").unwrap();

        // 1. Trigger refresh_devices + immediate sign_out; only release the 200 OK after both
        //    the server has received request #1 and sign_out() has finished.
        app.press("start-stale-refresh").unwrap();
        signed_out_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("sign_out completed");
        req1_seen_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("mock server received req1");
        let _ = req1_release_tx.send(());
        req1_sent_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("mock server sent stale 200 OK");
        // Yield briefly on the engine loop so the stale async task finishes processing.
        let deadline = Instant::now() + Duration::from_millis(400);
        while Instant::now() < deadline {
            app.wait_for("start-stale-refresh").unwrap();
            if OBS.lock().unwrap().as_ref().is_some_and(|o| o.1 > 0) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let (signed_in, dev_len, _) = OBS.lock().unwrap().clone().unwrap();
        assert!(!signed_in);
        assert_eq!(dev_len, 0, "stale refresh_devices must not repopulate after sign_out");

        // 2. HTTP 401 clears token & devices automatically and emits session-expired toast.
        app.press("reauth-401").unwrap();
        app.wait_for("登录已过期，请重新登录中继服务器")
            .unwrap_or_else(|_| panic!("expected 401 expired toast; obs={:?}", *OBS.lock().unwrap()));
        let (signed_in2, dev_len2, toast2) = OBS.lock().unwrap().clone().unwrap();
        assert!(!signed_in2, "HTTP 401 must clear auth_token");
        assert_eq!(dev_len2, 0);
        assert_eq!(toast2.as_deref(), Some("登录已过期，请重新登录中继服务器"));

        let _ = srv_handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_settings_rejects_invalid_server_syncs_normalized_host_and_toast_seq_advances() {
        use nsh_core::element::Os;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;
        use std::sync::Mutex;

        let _guard = crate::tests::test_config_lock();
        let dir = crate::tests::reset_isolated_test_config_dir("settings-val");
        let cfg_path = dir.join("config.json");

        static PATH_SLOT: Mutex<Option<String>> = Mutex::new(None);
        static CHECK_OBS: Mutex<Option<(String, String, bool, u64, Option<String>)>> = Mutex::new(None);

        #[component]
        fn SettingsValHarness() -> impl IntoElement {
            let st = AppState::init();
            let p = std::path::PathBuf::from(PATH_SLOT.lock().unwrap().clone().unwrap());
            st.config_path.set(p);
            st.set_config(AppConfig::default());

            // 1. Invalid `https://` is rejected and does NOT overwrite saved `server_host`.
            let orig_host = st.get_config_untracked().server_host;
            st.server_input.set("https://".to_string());
            st.save_settings_inputs();
            assert_eq!(st.get_config_untracked().server_host, orig_host);
            assert_eq!(st.toast.get_untracked().as_deref(), Some("无效的服务器地址"));

            // 2. Normalized URL syncs `server_input` back so `has_unsaved_settings()` clears cleanly.
            st.server_input.set("https://relay.example.com/".to_string());
            st.save_settings_inputs();
            assert_eq!(st.get_config_untracked().server_host, "relay.example.com");
            assert_eq!(st.server_input.get_untracked(), "relay.example.com");
            assert!(!st.has_unsaved_settings());

            // 3. Repeated identical toasts increment generation counter monotonically.
            let g0 = st.toast_gen.get();
            st.show_toast("same");
            let g1 = st.toast_gen.get();
            st.show_toast("other");
            st.show_toast("same");
            let g3 = st.toast_gen.get();
            assert_eq!(g1, g0 + 1);
            assert_eq!(g3, g0 + 3);

            *CHECK_OBS.lock().unwrap() = Some((
                st.get_config_untracked().server_host,
                st.server_input.get_untracked(),
                st.has_unsaved_settings(),
                g3 - g0,
                st.toast.get_untracked(),
            ));
            view().flex_1().child(text("settings-val-done"))
        }

        *PATH_SLOT.lock().unwrap() = Some(cfg_path.display().to_string());
        let mut cfg = EngineConfig::new(nsh_testing::windowed_root::<SettingsValHarness>());
        cfg.environment.os = Os::Linux;
        let mut app = Headless::start(cfg).expect("headless starts");
        app.wait_for("settings-val-done").expect("component mounted");
        let obs = CHECK_OBS.lock().unwrap().clone().expect("assertions ran");
        assert_eq!(obs.0, "relay.example.com");
        assert_eq!(obs.1, "relay.example.com");
        assert!(!obs.2);
        assert_eq!(obs.3, 3);
        assert_eq!(obs.4.as_deref(), Some("same"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_duplicate_upload_enqueue_preserves_in_flight_staged_file() {
        let mut staged: HashMap<String, VecDeque<PathBuf>> = HashMap::new();
        let mut removed: Vec<PathBuf> = Vec::new();
        let p1 = PathBuf::from("/tmp/relaydesk-upload/sub1/photo.jpg");
        let p2 = PathBuf::from("/tmp/relaydesk-upload/sub2/photo.jpg");

        // Upload #1 enqueues successfully and is registered.
        apply_temp_upload_enqueue(
            &mut staged,
            false,
            true,
            "photo.jpg".into(),
            p1.clone(),
            |p| removed.push(p),
        );
        // Duplicate filename upload #2 fails `upload_path` (`enqueued == false`).
        apply_temp_upload_enqueue(
            &mut staged,
            false,
            false,
            "photo.jpg".into(),
            p2.clone(),
            |p| removed.push(p),
        );

        assert_eq!(removed, vec![p2], "only failed upload #2 may be deleted");
        assert_eq!(
            staged.get("photo.jpg").map(|q| q.iter().cloned().collect::<Vec<_>>()),
            Some(vec![p1]),
            "in-flight upload #1 must remain registered"
        );
    }

    #[test]
    fn reconnect_cleans_staged_uploads_and_fails_only_in_flight_transfers() {
        let mut staged: HashMap<String, VecDeque<PathBuf>> = HashMap::new();
        let p1 = PathBuf::from("/tmp/relaydesk-upload/a/file1.bin");
        let p2 = PathBuf::from("/tmp/relaydesk-upload/b/file2.bin");
        staged.entry("file1.bin".into()).or_default().push_back(p1.clone());
        staged.entry("file2.bin".into()).or_default().push_back(p2.clone());

        let mut transfers = vec![
            TransferItem {
                id: 1,
                name: "file1.bin".into(),
                done_bytes: 50,
                total_bytes: 100,
                is_upload: true,
                finished: None,
            },
            TransferItem {
                id: 2,
                name: "already-done.txt".into(),
                done_bytes: 10,
                total_bytes: 10,
                is_upload: false,
                finished: Some((true, "ok".into())),
            },
        ];

        let drained = reset_transfers_for_disconnect(&mut staged, &mut transfers, "timeout");
        assert!(staged.is_empty());
        assert_eq!(drained.len(), 2);
        assert!(drained.contains(&p1) && drained.contains(&p2));
        assert_eq!(
            transfers[0].finished,
            Some((false, "连接已中断 (timeout)".into()))
        );
        assert_eq!(transfers[1].finished, Some((true, "ok".into())));
    }
}
