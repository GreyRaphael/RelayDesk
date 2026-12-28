mod helpers;
mod session;
#[cfg(test)]
mod tests;

pub use helpers::{picked_upload_base_dir, remove_temp_upload, remove_temp_upload_async};
pub(crate) use helpers::{
    backfill_saved_device_meta, backfill_saved_device_os, clear_saved_lan_pin,
    is_http_unauthorized_error, merge_wayland_restore_token, prune_transfers, random_6_digit_pin,
    should_pause_stream_for,
};
#[cfg(test)]
pub(crate) use helpers::{
    apply_temp_upload_enqueue, reset_transfers_for_disconnect, sweep_stale_upload_dirs,
    truncate_terminal_history,
};
use helpers::sweep_stale_upload_dirs_async;
pub use session::{
    FilesState, MobileState, SessionPopover, SessionTab, TerminalMode, TerminalState, TransferItem,
};

use crate::bridge::{AutoConnectRequest, PlatformBridge, platform_bridge};
use crate::i18n::Tr;
use crate::video_renderer::{
    HeadlessAutoResAction, ScaleMode, VideoFrameHub, decide_headless_auto_res,
    viewer_physical_display_size_untracked,
};
use nsh_core::prelude::*;
use relaydesk_core::{
    HostStatus,
    codec::CodecPreference,
    config::{AppConfig, SavedDeviceKind, UiLanguage},
    file_transfer::default_downloads_dir,
    transport::{
        api_client::RelayApiClient,
        lan::{DiscoveredLanPeer, local_lan_ipv4s, scan_lan_peers},
        ws_client::ServerEndpoint,
    },
    viewer::{ConnectTarget, QualityPreset, ViewerEvent, ViewerSession},
};
use relaydesk_proto::{DeviceInfo, FileConflictPolicy};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tracing::{info, warn};

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);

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
    devices_req_gen: Rc<Cell<u64>>,

    // Login form
    pub server_input: Signal<String>,
    pub username_input: Signal<String>,
    pub password_input: Signal<String>,
    pub proxy_input: Signal<String>,
    pub tls_sni_input: Signal<String>,
    pub show_proxy: Signal<bool>,
    pub signing_in: Signal<bool>,
    pub login_error: Signal<Option<String>>,

    // Settings inputs
    pub device_name_input: Signal<String>,

    // Devices & LAN discovery
    pub search_query: Signal<String>,
    pub devices: Signal<Vec<DeviceInfo>>,
    pub devices_loading: Signal<bool>,
    pub lan_peers: Signal<Vec<DiscoveredLanPeer>>,
    pub lan_scanning: Signal<bool>,
    pub remembered_lan_pins: Rc<RefCell<HashMap<String, String>>>,

    // Desktop-only host & Windows Service / VDD state
    pub host_running: Signal<bool>,
    pub host_status: Signal<HostStatus>,
    pub local_lan_addrs: Signal<Vec<String>>,
    pub service_running: Signal<bool>,
    pub vdd_installed: Signal<bool>,
    pub main_window: Rc<RefCell<Option<nsh_core::element::desktop::WindowRef>>>,
    win_poll_gen: Rc<Cell<u64>>,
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
        let initial_poll = bridge.poll_host_state(true);
        let initial_service_running = initial_poll.service_running;
        let cfg_path = initial_poll
            .service_config_path
            .unwrap_or_else(|| bridge.initial_config_path());
        let cfg = AppConfig::load_or_default(&cfg_path);
        let initial_host_status = initial_poll.host_status;
        let initial_host_running = matches!(initial_host_status, HostStatus::Running { .. });
        let initial_vdd_installed = initial_poll.vdd_installed.unwrap_or(false);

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
            show_proxy: signal(cfg.http_proxy.is_some() || cfg.tls_sni_override.is_some()),
            signing_in: signal(false),
            login_error: signal(None),
            device_name_input: signal(cfg.device_name.clone()),
            show_login: signal(false),
            settings_open: signal(false),
            pin_prompt_open,
            pin_prompt,
            active_tab: signal(None),
            sessions: signal(Vec::new()),
            toast: signal(None),
            toast_gen: Rc::new(Cell::new(0)),
            auth_gen: Rc::new(Cell::new(0)),
            devices_req_gen: Rc::new(Cell::new(0)),
            search_query: signal(String::new()),
            devices: signal(Vec::new()),
            devices_loading: signal(false),
            lan_peers: signal(Vec::new()),
            lan_scanning: signal(false),
            remembered_lan_pins: Rc::new(RefCell::new(HashMap::new())),
            host_running: signal(initial_host_running),
            host_status: signal(initial_host_status),
            local_lan_addrs: signal(if bridge.is_host_capable() {
                local_lan_ipv4s()
            } else {
                Vec::new()
            }),
            service_running: signal(initial_service_running),
            vdd_installed: signal(initial_vdd_installed),
            main_window: Rc::new(RefCell::new(None)),
            win_poll_gen: Rc::new(Cell::new(0)),
            config_data: Rc::new(RefCell::new(cfg)),
            config_rev: signal(0),
            dark_mode,
            language,
        };

        // Sweep stale orphan staged upload directories from prior crashed runs.
        sweep_stale_upload_dirs_async(picked_upload_base_dir(), Duration::from_secs(3600));

        // Initial background refreshes
        if state.is_signed_in() {
            state.refresh_devices();
        }
        state.scan_lan();

        // Desktop-only periodic host & Windows Service status poll (non-overlapping, off UI thread).
        if state.bridge.is_host_capable() {
            let st = state.clone();
            state.app_owner.run(|| {
                spawn(async move {
                    loop {
                        timer(Duration::from_secs(2)).await;
                        let bridge = Arc::clone(&st.bridge);
                        let cur_path = st.config_path.get_untracked();
                        let fallback_path = bridge.initial_config_path();
                        let poll = tokio::task::spawn_blocking(move || {
                            let snap = bridge.poll_host_state(false);
                            let target_path = snap.service_config_path.unwrap_or(fallback_path);
                            let switched_cfg = if target_path != cur_path {
                                let loaded = AppConfig::load_or_default(&target_path);
                                Some((target_path, loaded))
                            } else {
                                None
                            };
                            (snap.host_status, snap.service_running, switched_cfg)
                        })
                        .await;
                        if let Ok((status, svc_running, switched_cfg)) = poll {
                            st.apply_host_poll_result(status, svc_running, switched_cfg);
                        }
                    }
                });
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

    pub fn dismiss_login(&self) {
        if self.show_login.get_untracked() || self.signing_in.get_untracked() {
            self.auth_gen.set(self.auth_gen.get().wrapping_add(1));
        }
        self.signing_in.set(false);
        self.login_error.set(None);
        self.show_login.set(false);
    }

    pub fn apply_auto_connect(&self, auto: AutoConnectRequest) {
        self.dismiss_login();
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

    pub fn save_config(&self) -> bool {
        let latest_tok = self.bridge.latest_wayland_restore_token();
        {
            let mut cfg_mut = self.config_data.borrow_mut();
            merge_wayland_restore_token(&mut cfg_mut, latest_tok);
        }
        let cfg = self.get_config_untracked();
        let path = self.config_path.get_untracked();
        if let Err(e) = cfg.save(&path) {
            warn!(error = %e, path = %path.display(), "failed to save config");
            let tr = Tr(self.language.get_untracked());
            self.show_toast(if tr.is_zh() {
                format!("保存配置失败：{e}")
            } else {
                format!("Failed to save config: {e}")
            });
            false
        } else {
            true
        }
    }

    fn sync_inputs_from_config(&self, cfg: &AppConfig) {
        self.device_name_input.set(cfg.device_name.clone());
        self.server_input.set(cfg.server_host.clone());
        self.username_input.set(cfg.username.clone());
        self.proxy_input
            .set(cfg.http_proxy.clone().unwrap_or_default());
        self.tls_sni_input
            .set(cfg.tls_sni_override.clone().unwrap_or_default());
        self.show_proxy
            .set(cfg.http_proxy.is_some() || cfg.tls_sni_override.is_some());
        self.dark_mode.set(cfg.dark_mode);
        self.language.set(cfg.language);
    }

    pub(crate) fn apply_config_path_switch(&self, new_path: PathBuf, new_cfg: AppConfig) {
        if new_path == self.config_path.get_untracked() {
            return;
        }
        let prev_cfg = self.get_config_untracked();
        let auth_changed = prev_cfg.auth_token != new_cfg.auth_token
            || !prev_cfg
                .server_host
                .trim()
                .eq_ignore_ascii_case(new_cfg.server_host.trim())
            || prev_cfg.use_tls != new_cfg.use_tls;
        let dirty = self.has_unsaved_settings_untracked();
        self.config_path.set(new_path);
        self.set_config(new_cfg.clone());
        if auth_changed {
            self.auth_gen.set(self.auth_gen.get().wrapping_add(1));
            self.devices_req_gen
                .set(self.devices_req_gen.get().wrapping_add(1));
            self.devices_loading.set(false);
            self.devices.set(Vec::new());
            if new_cfg.auth_token.is_some() {
                self.refresh_devices();
            }
        }
        if dirty {
            let tr = Tr(self.language.get_untracked());
            self.show_toast(tr.pick(
                "检测到配置文件已切换，保留当前未保存的设置编辑",
                "Config file switched; keeping your unsaved settings edits",
            ));
        } else {
            self.sync_inputs_from_config(&new_cfg);
        }
    }

    pub(crate) fn apply_host_poll_result(
        &self,
        status: HostStatus,
        svc_running: bool,
        switched_cfg: Option<(PathBuf, AppConfig)>,
    ) {
        if let Some((path, cfg)) = switched_cfg {
            self.apply_config_path_switch(path, cfg);
        }
        let running = matches!(status, HostStatus::Running { .. });
        self.service_running.set(svc_running);
        self.host_status.set(status);
        self.host_running.set(running);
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
                let status = self.bridge.host_status();
                self.host_running
                    .set(matches!(status, HostStatus::Running { .. }));
                self.host_status.set(status);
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
        let server = self.server_input.get();
        let proxy = self.proxy_input.get();
        let sni = self.tls_sni_input.get();
        let saved_proxy = cfg.http_proxy.as_deref().unwrap_or("");
        let saved_sni = cfg.tls_sni_override.as_deref().unwrap_or("");
        name.trim() != cfg.device_name.trim()
            || server.trim() != cfg.server_host.trim()
            || proxy.trim() != saved_proxy.trim()
            || sni.trim() != saved_sni.trim()
    }

    pub fn has_unsaved_settings_untracked(&self) -> bool {
        let cfg = self.get_config_untracked();
        let name = self.device_name_input.get_untracked();
        let server = self.server_input.get_untracked();
        let proxy = self.proxy_input.get_untracked();
        let sni = self.tls_sni_input.get_untracked();
        let saved_proxy = cfg.http_proxy.as_deref().unwrap_or("");
        let saved_sni = cfg.tls_sni_override.as_deref().unwrap_or("");
        name.trim() != cfg.device_name.trim()
            || server.trim() != cfg.server_host.trim()
            || proxy.trim() != saved_proxy.trim()
            || sni.trim() != saved_sni.trim()
    }

    pub fn set_lan_pin(&self, pin: String) -> bool {
        let trimmed = pin.trim().to_string();
        let prev_token = self.get_config_untracked().direct_token;
        self.update_config(|c| {
            c.direct_token = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.clone())
            };
        });
        if !self.save_config() {
            self.update_config(|c| c.direct_token = prev_token);
            return false;
        }
        if self.is_host_capable() && self.host_running.get_untracked() {
            self.reload_running_host()
        } else {
            true
        }
    }

    pub fn generate_random_lan_pin_checked(&self) -> (String, bool) {
        let pin = random_6_digit_pin();
        let ok = self.set_lan_pin(pin.clone());
        (pin, ok)
    }

    pub fn save_settings_inputs(&self) {
        let name = self.device_name_input.get_untracked().trim().to_string();
        let server = self.server_input.get_untracked().trim().to_string();
        let proxy = self.proxy_input.get_untracked().trim().to_string();
        let sni = self.tls_sni_input.get_untracked().trim().to_string();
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

        let (norm_host, tls) = parsed_server;
        let prev_cfg = self.get_config_untracked();
        let server_changed = !prev_cfg
            .server_host
            .trim()
            .eq_ignore_ascii_case(norm_host.trim())
            || prev_cfg.use_tls != tls;
        let cleared_auth = prev_cfg.auth_token.is_some() && server_changed;
        if cleared_auth {
            self.auth_gen.set(self.auth_gen.get().wrapping_add(1));
            self.devices_loading.set(false);
            self.devices.set(Vec::new());
        }
        self.server_input.set(norm_host.clone());
        self.update_config(|c| {
            if !name.is_empty() {
                c.device_name = name;
            }
            c.server_host = norm_host;
            c.use_tls = tls;
            if cleared_auth {
                c.auth_token = None;
            }
            c.http_proxy = if proxy.is_empty() { None } else { Some(proxy) };
            c.tls_sni_override = if sni.is_empty() { None } else { Some(sni) };
            if server_changed {
                c.tls_cert_sha256 = None;
                c.tls_insecure_skip_verify = false;
            }
        });
        if !self.save_config() {
            return;
        }

        if self.reload_running_host() {
            if cleared_auth {
                self.show_toast(tr.pick(
                    "设置已保存，因服务器地址已变更，请重新登录",
                    "Settings saved; server changed, please sign in again",
                ));
            } else {
                self.show_toast(tr.pick("设置已保存", "Settings saved"));
            }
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
        let tr = Tr(self.language.get_untracked());

        if server.is_empty() || user.is_empty() || pass.is_empty() {
            self.login_error.set(Some(
                tr.pick("请填写服务器地址、用户名和密码", "Please enter server, username, and password")
                    .to_string(),
            ));
            return;
        }

        let proxy_opt = if proxy.is_empty() { None } else { Some(proxy) };
        let sni_opt = if sni.is_empty() { None } else { Some(sni) };
        let Some((norm_host, use_tls)) = ServerEndpoint::parse_user_input(&server) else {
            self.login_error.set(Some(tr.pick("无效的服务器地址", "Invalid server address").to_string()));
            return;
        };
        let prev_cfg = self.get_config_untracked();
        let server_changed = !prev_cfg
            .server_host
            .trim()
            .eq_ignore_ascii_case(norm_host.trim())
            || prev_cfg.use_tls != use_tls;
        let endpoint = ServerEndpoint {
            host: norm_host.clone(),
            use_tls,
            http_proxy: proxy_opt.clone(),
            tls_sni_override: sni_opt.clone(),
            // Preserve advanced config.json-only overrides only for the same server/TLS mode.
            tls_cert_sha256: (!server_changed)
                .then(|| prev_cfg.tls_cert_sha256.clone())
                .flatten(),
            tls_insecure_skip_verify: !server_changed && prev_cfg.tls_insecure_skip_verify,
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

                // Ignore completion if the user backed out to LAN or changed auth state meanwhile.
                if st.auth_gen.get() != start_gen {
                    return;
                }
                st.signing_in.set(false);
                if !st.show_login.get_untracked() {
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
                            if server_changed {
                                c.tls_cert_sha256 = None;
                                c.tls_insecure_skip_verify = false;
                            }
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
        let saved = self.save_config();
        let reloaded = self.reload_running_host();
        if saved && reloaded {
            let tr = Tr(self.language.get_untracked());
            self.show_toast(tr.pick("已退出中继账号", "Signed out of relay server"));
        }
    }

    pub fn refresh_devices(&self) {
        let cfg = self.get_config_untracked();
        let (Some(token), Some(endpoint)) = (cfg.auth_token.clone(), cfg.server_endpoint()) else {
            return;
        };
        let auth_gen = self.auth_gen.get();
        let req_gen = self.devices_req_gen.get().wrapping_add(1);
        self.devices_req_gen.set(req_gen);
        self.devices_loading.set(true);
        let st = self.clone();
        self.app_owner.run(|| {
            spawn(async move {
                let res: anyhow::Result<Vec<DeviceInfo>> = async {
                    let api = RelayApiClient::new(endpoint)?;
                    api.list_devices(&token).await
                }
                .await;
                if st.auth_gen.get() != auth_gen || st.devices_req_gen.get() != req_gen {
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
                        let tr = Tr(st.language.get_untracked());
                        st.show_toast(if tr.is_zh() {
                            format!("刷新设备失败：{e}")
                        } else {
                            format!("Failed to refresh devices: {e}")
                        });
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
                let mut backfilled = false;
                st.update_config(|c| {
                    backfilled = backfill_saved_device_os(c, &peers);
                });
                if backfilled {
                    st.save_config();
                }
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
                    let (pin, ok) = self.generate_random_lan_pin_checked();
                    if ok {
                        auto_pin = Some(pin);
                    }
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
                    let tr = Tr(self.language.get_untracked());
                    self.show_toast(if tr.is_zh() {
                        format!("启动被控端失败：{e}")
                    } else {
                        format!("Failed to start host: {e}")
                    });
                }
            }
        } else {
            if self.service_running.get_untracked() {
                let tr = Tr(self.language.get_untracked());
                self.show_toast(tr.pick(
                    "Windows 系统服务需在「设置 → Windows 增强功能」中卸载",
                    "Uninstall the Windows Service in Settings → Windows Integration",
                ));
                return;
            }
            self.bridge.stop_host();
            self.host_running.set(false);
            self.host_status.set(HostStatus::Stopped);
        }
    }

    async fn poll_windows_admin_status_once(&self) -> Option<(bool, bool)> {
        let bridge = Arc::clone(&self.bridge);
        let cur_path = self.config_path.get_untracked();
        let fallback_path = bridge.initial_config_path();
        let res = tokio::task::spawn_blocking(move || {
            let snap = bridge.poll_host_state(true);
            let target_path = snap.service_config_path.unwrap_or(fallback_path);
            let switched_cfg = if target_path != cur_path {
                let loaded = AppConfig::load_or_default(&target_path);
                Some((target_path, loaded))
            } else {
                None
            };
            (
                snap.host_status,
                snap.service_running,
                switched_cfg,
                snap.vdd_installed.unwrap_or(false),
            )
        })
        .await;
        if let Ok((status, svc_running, switched_cfg, vdd_installed)) = res {
            self.apply_host_poll_result(status, svc_running, switched_cfg);
            self.vdd_installed.set(vdd_installed);
            Some((svc_running, vdd_installed))
        } else {
            None
        }
    }

    pub fn refresh_windows_admin_status(&self) {
        let st = self.clone();
        self.app_owner.run(|| {
            spawn(async move {
                let _ = st.poll_windows_admin_status_once().await;
            });
        });
    }

    /// Briefly polls Windows Service / VDD state after launching an elevated UAC helper so the
    /// Settings UI updates automatically without requiring a manual refresh button.
    /// Uses stepped backoff (1s * 15 + 3s * 15 = 60s) and stops early when Settings closes.
    pub fn poll_windows_admin_status_after_uac(
        &self,
        expect_service: Option<bool>,
        expect_vdd: Option<bool>,
    ) {
        let next_gen = self.win_poll_gen.get().wrapping_add(1);
        self.win_poll_gen.set(next_gen);
        let st = self.clone();
        self.app_owner.run(|| {
            spawn(async move {
                let mut wait_svc = expect_service;
                let mut wait_vdd = expect_vdd;
                for step in 0..30 {
                    let delay = if step < 15 {
                        Duration::from_secs(1)
                    } else {
                        Duration::from_secs(3)
                    };
                    timer(delay).await;
                    if st.win_poll_gen.get() != next_gen || !st.settings_open.get_untracked() {
                        return;
                    }
                    if let Some((svc_running, vdd_installed)) =
                        st.poll_windows_admin_status_once().await
                    {
                        if wait_svc.is_some_and(|e| svc_running == e) {
                            wait_svc = None;
                        }
                        if wait_vdd.is_some_and(|e| vdd_installed == e) {
                            wait_vdd = None;
                        }
                        if wait_svc.is_none() && wait_vdd.is_none() {
                            return;
                        }
                    }
                }
            });
        });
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
            let tr = Tr(self.language.get_untracked());
            self.show_toast(tr.pick(
                "请先登录中继服务器",
                "Please sign in to the relay server first",
            ));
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
        self.connect_lan_with_os(ip, port, pin, display_name, None);
    }

    pub fn connect_lan_with_os(
        &self,
        ip: String,
        port: u16,
        pin: String,
        display_name: Option<String>,
        os: Option<String>,
    ) {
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
        let resolved_os = os
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.lan_peers
                    .get_untracked()
                    .into_iter()
                    .find(|p| p.ip == ip && p.direct_port == port && !p.os.trim().is_empty())
                    .map(|p| p.os)
            })
            .unwrap_or_default();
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
                resolved_os.clone(),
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
            resolved_os,
            target,
            cfg.codec_preference,
            Some(key),
        );
    }

    pub fn connect_direct_input(&self, raw_addr: &str, raw_pin: &str) -> bool {
        let raw = raw_addr.trim();
        let pin = raw_pin.trim().to_string();
        if raw.is_empty() {
            return false;
        }
        let (ip, port) = match crate::bridge::parse_host_port(raw, 21121) {
            Ok(pair) => pair,
            Err(_) => {
                let tr = Tr(self.language.get_untracked());
                self.show_toast(tr.pick(
                    "无效的地址或端口（IPv6 请使用 [::1]:21121）",
                    "Invalid host or port (use [::1]:21121 for IPv6)",
                ));
                return false;
            }
        };
        self.connect_lan(ip, port, pin, None);
        true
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

        // Allocate each `SessionTab` inside its own `Owner` root under `app_owner` (NOT a
        // caller's transient `when(...)`/`dynamic(...)` owner). `close_session()` disposes this
        // root after unmounting so closed sessions leak zero signals or spawned event tasks.
        let (session_owner, tab) = self.app_owner.run(|| {
            nsh_core::element::reactive::create_root(|| SessionTab {
            owner: Owner::current(),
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
            active_popover: signal(None),
            show_shortcuts: signal(false),
            toolbar_collapsed: signal(false),
            fullscreen: signal(false),
            key_grab_enabled: signal(false),
            stream_paused_sent: Rc::new(Cell::new(false)),
            zoom: signal(1.0),
            pan_x: signal(0.0),
            pan_y: signal(0.0),
            canvas_bounds: signal((1280.0, 720.0)),
            has_remote_cursor: signal(false),
            last_local_mouse_at: Rc::new(Cell::new(None)),
            desktop_mouse_up_hook: Rc::new(RefCell::new(None)),
            closing: Arc::new(AtomicBool::new(false)),
            files: FilesState {
                show_files: signal(false),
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
            },
            term: TerminalState {
                terminal_mode: signal(TerminalMode::Closed),
                term_id: signal(0),
                term_ref: component_ref(),
                term_open_sent: signal(false),
                term_exit_msg: signal(None),
                term_cols: signal(if crate::theme::is_mobile() { 48 } else { 100 }),
                term_rows: signal(24),
                term_pending: Rc::new(RefCell::new(Vec::new())),
                term_history: Rc::new(RefCell::new(Vec::new())),
            },
            mobile: MobileState {
                mobile_input_active: signal(false),
                mobile_keys_fn: signal(false),
                mobile_show_virtual_mouse: signal(true),
                mobile_show_lr_buttons: signal(false),
                mobile_toolbar_expanded: signal(true),
                mobile_wheel_offset_y: signal(0.0),
                virtual_ctrl: signal(false),
                virtual_alt: signal(false),
                virtual_shift: signal(false),
                virtual_meta: signal(false),
            },
            tunnels: signal(Vec::new()),
            tunnel_local_port: signal("18080".to_string()),
            tunnel_target_host: signal("127.0.0.1".to_string()),
            tunnel_target_port: signal("8080".to_string()),
            })
        });

        self.sessions.update(|list| list.push(tab.clone()));
        self.active_tab.set(Some(id));

        let st = self.clone();
        let tab_ev = tab.clone();
        session_owner.run(|| {
            spawn(async move {
                // Inside `nsh_core::spawn`, NSH has entered its multi-threaded Tokio runtime,
                // so spawning the viewer network/decode driver here never panics when triggered
                // from synchronous UI `on_press` handlers or `AppState::init`.
                tokio::spawn(driver_fut);
                let mut headless_warned = false;
                while let Some(ev) = event_rx.recv().await {
                if tab_ev.closing.load(Ordering::Acquire) {
                    break;
                }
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
                        if !os.is_empty() || !hostname.is_empty() {
                            let mut changed = false;
                            st.update_config(|c| {
                                changed = backfill_saved_device_meta(
                                    &mut c.saved_devices,
                                    &tab_ev.target_key,
                                    &os,
                                    &hostname,
                                );
                            });
                            if changed {
                                st.save_config();
                            }
                        }
                        tab_ev.remote_size.set((width, height));
                        if tab_ev.initial_res.get_untracked().is_none() && width > 0 && height > 0 {
                            tab_ev.initial_res.set(Some((width, height)));
                        }
                        tab_ev.auto_res_tried.set(false);
                        headless_warned = false;
                        tab_ev.reconnecting.set(None);
                        tab_ev.disconnected.set(None);
                        let pause = should_pause_stream_for(
                            st.active_tab.get_untracked(),
                            tab_ev.id,
                            tab_ev.term.terminal_mode.get_untracked(),
                        );
                        tab_ev.stream_paused_sent.set(pause);
                        if pause {
                            tab_ev.handle.set_stream_paused(true);
                        }
                        if tab_ev.term.terminal_mode.get_untracked() != TerminalMode::Closed
                            && !tab_ev.term.term_open_sent.get_untracked()
                        {
                            let c = tab_ev.term.term_cols.get_untracked();
                            let r = tab_ev.term.term_rows.get_untracked();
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
                        let (cur_w, cur_h) = displays
                            .iter()
                            .find(|d| d.index == active_index)
                            .map(|d| (d.width, d.height))
                            .filter(|&(w, h)| w > 0 && h > 0)
                            .unwrap_or_else(|| tab_ev.remote_size.get_untracked());
                        tab_ev.displays.set(displays);
                        tab_ev.active_display.set(active_index);
                        tab_ev.modes.set(modes.clone());
                        tab_ev.is_headless.set(is_headless);
                        if tab_ev.initial_res.get_untracked().is_none() && cur_w > 0 && cur_h > 0 {
                            tab_ev.initial_res.set(Some((cur_w, cur_h)));
                        }

                        // Auto-upgrade tiny headless resolution using the viewer's physical monitor
                        // size (not the default 1160x740 window bounds), and warn once when the host
                        // driver only exposes low modes such as 640x480.
                        let target = viewer_physical_display_size_untracked(
                            st.main_window.borrow().as_ref(),
                            tab_ev.canvas_bounds.get_untracked(),
                        );
                        match decide_headless_auto_res(
                            is_headless,
                            (cur_w, cur_h),
                            target,
                            &modes,
                            tab_ev.auto_res_tried.get_untracked(),
                            headless_warned,
                        ) {
                            HeadlessAutoResAction::Switch(best) => {
                                tab_ev.auto_res_tried.set(true);
                                tab_ev.handle.set_resolution(best.width, best.height);
                            }
                            HeadlessAutoResAction::WarnOnly => {
                                headless_warned = true;
                                let tr = Tr(st.language.get_untracked());
                                tab_ev.notice.set(Some(if tr.is_zh() {
                                    format!(
                                        "远端无头主机驱动仅提供 {cur_w}×{cur_h}，请在远端安装虚拟显示器驱动或插入 HDMI 欺骗器以解锁 1080P/2K"
                                    )
                                } else {
                                    format!(
                                        "Headless host driver only exposes {cur_w}×{cur_h}; install the Virtual Display Driver or plug in an HDMI dummy plug for 1080p/2K"
                                    )
                                }));
                            }
                            HeadlessAutoResAction::None => {}
                        }
                    }
                    ViewerEvent::ResolutionChanged {
                        ok,
                        width,
                        height,
                        error,
                    } => {
                        let tr = Tr(st.language.get_untracked());
                        if ok {
                            tab_ev.remote_size.set((width, height));
                            tab_ev.notice.set(Some(if tr.is_zh() {
                                format!("分辨率已切换至 {width}×{height}")
                            } else {
                                format!("Resolution changed to {width}×{height}")
                            }));
                        } else if let Some(err) = error {
                            tab_ev.notice.set(Some(if tr.is_zh() {
                                format!("切换分辨率失败：{err}")
                            } else {
                                format!("Failed to change resolution: {err}")
                            }));
                        }
                    }
                    ViewerEvent::Clipboard(text) => {
                        // Sync remote clipboard text directly into NSH's cross-platform clipboard (works on Android too!).
                        drop(set_clipboard_text(text));
                    }
                    ViewerEvent::FileList {
                        path,
                        parent,
                        entries,
                        error,
                    } => {
                        tab_ev.files.files_loading.set(false);
                        tab_ev.files.remote_path.set(path);
                        tab_ev.files.remote_parent.set(parent);
                        tab_ev.files.remote_entries.set(entries);
                        tab_ev.files.files_error.set(error);
                    }
                    ViewerEvent::TransferProgress {
                        id: tid,
                        name,
                        done_bytes,
                        total_bytes,
                        is_upload,
                    } => {
                        tab_ev.files.transfers.update(|list| {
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
                        tab_ev.files.transfers.update(|list| {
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
                            if ok && tab_ev.files.show_files.get_untracked() {
                                tab_ev
                                    .handle
                                    .list_files(tab_ev.files.remote_path.get_untracked());
                            }
                        } else {
                            let tr = Tr(st.language.get_untracked());
                            let msg = if ok {
                                if tr.is_zh() {
                                    format!("下载完成：{name} ({detail})")
                                } else {
                                    format!("Downloaded: {name} ({detail})")
                                }
                            } else if tr.is_zh() {
                                format!("下载失败：{name} ({detail})")
                            } else {
                                format!("Download failed: {name} ({detail})")
                            };
                            tab_ev.notice.set(Some(msg));
                        }
                    }
                    ViewerEvent::TerminalOutput { id: tid, data } => {
                        if tid == tab_ev.term.term_id.get_untracked() {
                            tab_ev.push_terminal_output(data);
                        }
                    }
                    ViewerEvent::TerminalClosed {
                        id: tid,
                        exit_code,
                        error,
                    } => {
                        if tid == tab_ev.term.term_id.get_untracked() {
                            tab_ev.term.term_open_sent.set(false);
                            let tr = Tr(st.language.get_untracked());
                            let msg = match (exit_code, error) {
                                (_, Some(err)) => {
                                    if tr.is_zh() {
                                        format!("终端启动失败：{err}")
                                    } else {
                                        format!("Terminal failed to start: {err}")
                                    }
                                }
                                (Some(code), None) => {
                                    if tr.is_zh() {
                                        format!("终端已退出 (exit {code})")
                                    } else {
                                        format!("Terminal exited (exit {code})")
                                    }
                                }
                                (None, None) => tr
                                    .pick("终端会话已结束", "Terminal session ended")
                                    .to_string(),
                            };
                            tab_ev.term.term_exit_msg.set(Some(msg));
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
                        tab_ev.term.term_open_sent.set(false);
                        tab_ev.handle_reconnect_transfers(&reason, st.language.get_untracked());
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
                        tab_ev.handle_reconnect_transfers(&reason, st.language.get_untracked());
                        if let Some(pk) = &lan_pin_key
                            && reason.contains("PIN") {
                                st.remembered_lan_pins.borrow_mut().remove(pk);
                                let mut cleared = false;
                                st.update_config(|c| {
                                    cleared = clear_saved_lan_pin(c, pk);
                                });
                                if cleared {
                                    st.save_config();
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
        if self.active_tab.get_untracked() == Some(id) {
            let next = self.sessions.get_untracked().last().map(|s| s.id);
            self.active_tab.set(next);
        }
        if let Some(tab) = to_close {
            let owner = tab.owner;
            tab.close_and_disconnect();
            // Dispose on the next frame so `each` finishes unmounting `session_view` cleanly
            // before signals owned by `owner` become invalid.
            self.app_owner.run(|| {
                spawn(async move {
                    next_frame().await;
                    if owner.is_live() {
                        owner.dispose();
                    }
                });
            });
        }
    }

    pub fn shutdown_all(&self) {
        self.bridge.set_key_grab(None);
        self.active_tab.set(None);
        let all = self.sessions.get_untracked();
        self.sessions.set(Vec::new());
        let mut owners = Vec::with_capacity(all.len());
        for s in all {
            owners.push(s.owner);
            s.close_and_disconnect();
        }
        if !owners.is_empty() {
            self.app_owner.run(|| {
                spawn(async move {
                    next_frame().await;
                    for owner in owners {
                        if owner.is_live() {
                            owner.dispose();
                        }
                    }
                });
            });
        }
        if self.is_host_capable() {
            self.bridge.stop_host();
        }
    }
}

