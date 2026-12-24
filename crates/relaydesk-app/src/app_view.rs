use crate::tray::{SystemTray, TrayAction};
use crate::video_canvas::RemoteViewerView;
use gpui_kit::{
    base::{Disableable, StyledExt},
    component::{
        button::{Button, ButtonVariants},
        input::{Input, InputState},
        label::Label,
        switch::Switch,
        ActiveTheme,
    },
    *,
};
use relaydesk_core::{
    codec::EncoderConfig,
    config::{AppConfig, SavedDevice, SavedDeviceKind},
    host::{HostConfig, HostRuntime, HostStatus, InProcessHostRuntime},
    platform::PlatformHostBackendFactory,
    transport::{
        api_client::RelayApiClient,
        lan::{DiscoveredLanPeer, scan_lan_peers},
        ws_client::ServerEndpoint,
    },
    viewer::{ConnectTarget, ViewerSession},
};
use relaydesk_proto::DeviceInfo;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

#[derive(Debug, Clone)]
pub enum AutoConnect {
    Lan { ip: String, port: u16, pin: String },
    Relay { device_id: String },
}

fn is_windows_service_running() -> bool {
    #[cfg(target_os = "windows")]
    {
        relaydesk_core::platform::windows_service::IpcHostRuntime::is_service_running()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

fn reload_windows_service() -> anyhow::Result<()> {
    #[cfg(target_os = "windows")]
    {
        relaydesk_core::platform::windows_service::request_service_reload()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(())
    }
}

const fn supports_windows_service_controls() -> bool {
    cfg!(target_os = "windows")
}

#[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
fn launch_windows_service_uac(flag: &str) -> anyhow::Result<()> {
    #[cfg(target_os = "windows")]
    {
        relaydesk_core::platform::windows_service::launch_elevated_service_command(flag)
    }
    #[cfg(not(target_os = "windows"))]
    {
        anyhow::bail!("Windows Service is only supported on Windows")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Home,
    Session(u64),
}

struct SessionTab {
    id: u64,
    target_key: String,
    title: String,
    viewer: Entity<RemoteViewerView>,
}

pub struct RelayDeskApp {
    rt: Arc<tokio::runtime::Runtime>,
    config_path: PathBuf,
    config: AppConfig,
    host_runtime: InProcessHostRuntime,
    host_enabled: bool,
    service_managed: bool,

    // Form inputs
    server_input: Entity<InputState>,
    username_input: Entity<InputState>,
    password_input: Entity<InputState>,
    proxy_input: Entity<InputState>,
    device_name_input: Entity<InputState>,
    direct_pin_input: Entity<InputState>,
    manual_ip_input: Entity<InputState>,
    manual_pin_input: Entity<InputState>,
    search_input: Entity<InputState>,

    // Runtime state
    relay_devices: Vec<DeviceInfo>,
    lan_peers: Vec<DiscoveredLanPeer>,
    status_message: String,
    next_session_id: u64,
    sessions: Vec<SessionTab>,
    active_tab: ActiveTab,

    // System tray & close interception
    _tray: Option<SystemTray>,
    tray_active: bool,
    minimize_to_tray_flag: Arc<AtomicBool>,
    _tray_task: Task<()>,
}

impl RelayDeskApp {
    pub fn new(
        rt: Arc<tokio::runtime::Runtime>,
        config_path: PathBuf,
        auto_connect: Option<AutoConnect>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let config = AppConfig::load_or_default(&config_path);
        let save_path = config_path.clone();
        let cfg_for_cb = config.clone();
        let backend = Arc::new(PlatformHostBackendFactory::new(
            rt.handle().clone(),
            config.wayland_restore_token.clone(),
            Some(Arc::new(move |new_tok| {
                let mut updated = AppConfig::load_or_default(&save_path);
                if updated.device_id.is_empty() {
                    updated = cfg_for_cb.clone();
                }
                updated.wayland_restore_token = Some(new_tok);
                let _ = updated.save(&save_path);
            })),
        ));
        let host_runtime = InProcessHostRuntime::new(rt.handle().clone(), backend);

        let server_display = if config.use_tls || config.server_host.is_empty() {
            config.server_host.clone()
        } else {
            format!("http://{}", config.server_host)
        };
        let server_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("remote.gewei.fun or https://remote.gewei.fun:8443")
                .default_value(server_display)
        });
        let username_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Username")
                .default_value(config.username.clone())
        });
        let password_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Password")
                .masked(true)
        });
        let proxy_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Optional HTTP proxy, e.g. http://127.0.0.1:1080")
                .default_value(config.http_proxy.clone().unwrap_or_default())
        });
        let device_name_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("This computer name")
                .default_value(config.device_name.clone())
        });
        let direct_pin_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("LAN direct PIN (optional)")
                .default_value(config.direct_token.clone().unwrap_or_default())
        });
        let manual_ip_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("192.168.1.50:21121")
        });
        let manual_pin_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Target LAN PIN")
        });
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search devices, IP, or ID...")
        });

        let service_managed = is_windows_service_running();
        let status_message = if service_managed {
            format!(
                "Windows Service active (Lock/UAC ready). Config: {}",
                config_path.display()
            )
        } else if config.auth_token.is_some() {
            format!("Loaded saved session for {}", config.server_host)
        } else {
            "Configure your relay domain and sign in, or scan LAN devices.".to_string()
        };

        let (tray, mut tray_rx) = SystemTray::spawn(config.language);
        let tray_active = tray.is_some();
        let minimize_to_tray_flag = Arc::new(AtomicBool::new(config.minimize_to_tray));
        let allow_quit_flag = Arc::new(AtomicBool::new(false));

        let min_flag_close = Arc::clone(&minimize_to_tray_flag);
        let quit_flag_close = Arc::clone(&allow_quit_flag);
        let parent_for_close = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            if quit_flag_close.load(Ordering::Acquire) {
                return true;
            }
            if tray_active && min_flag_close.load(Ordering::Acquire) {
                let _ = parent_for_close.update(cx, |this, cx| {
                    this.deactivate_current_session(cx);
                });
                window.minimize_window();
                return false;
            }
            true
        });

        let quit_flag_task = Arc::clone(&allow_quit_flag);
        let tray_task = cx.spawn_in(window, async move |weak, cx| {
            while let Some(action) = tray_rx.recv().await {
                let res = weak.update_in(cx, |this, window, cx| match action {
                    TrayAction::ShowWindow => {
                        window.activate_window();
                        cx.activate(true);
                        if let ActiveTab::Session(id) = this.active_tab {
                            if let Some(tab) = this.sessions.iter().find(|t| t.id == id) {
                                tab.viewer
                                    .update(cx, |v, cx| v.on_tab_activated(window, cx));
                            }
                        }
                    }
                    TrayAction::Quit => {
                        this.shutdown_all_and_quit(&quit_flag_task, window, cx);
                    }
                });
                if res.is_err() {
                    break;
                }
            }
        });

        let mut app = Self {
            rt,
            config_path,
            config,
            host_runtime,
            host_enabled: false,
            service_managed,
            server_input,
            username_input,
            password_input,
            proxy_input,
            device_name_input,
            direct_pin_input,
            manual_ip_input,
            manual_pin_input,
            search_input,
            relay_devices: Vec::new(),
            lan_peers: Vec::new(),
            status_message,
            next_session_id: 1,
            sessions: Vec::new(),
            active_tab: ActiveTab::Home,
            _tray: tray,
            tray_active,
            minimize_to_tray_flag,
            _tray_task: tray_task,
        };

        if app.config.auth_token.is_some() {
            app.refresh_relay_devices(cx);
        }
        match auto_connect {
            Some(AutoConnect::Lan { ip, port, pin }) => {
                app.connect_direct(ip, port, pin, window, cx);
            }
            Some(AutoConnect::Relay { device_id }) => {
                app.connect_relay_device(device_id, window, cx);
            }
            None => {}
        }
        app
    }

    fn shutdown_all_and_quit(
        &mut self,
        allow_quit: &AtomicBool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tabs: Vec<SessionTab> = std::mem::take(&mut self.sessions);
        for tab in tabs {
            tab.viewer.update(cx, |v, cx| v.cleanup(window, cx));
        }
        self.host_runtime.stop();
        allow_quit.store(true, Ordering::Release);
        cx.quit();
    }

    fn toggle_minimize_to_tray(&mut self, cx: &mut Context<Self>) {
        self.config.minimize_to_tray = !self.config.minimize_to_tray;
        self.minimize_to_tray_flag
            .store(self.config.minimize_to_tray, Ordering::Release);
        let _ = self.config.save(&self.config_path);
        self.status_message = if self.config.minimize_to_tray {
            "Closing window will minimize to system tray.".to_string()
        } else {
            "Closing window will exit RelayDesk.".to_string()
        };
        cx.notify();
    }

    fn trigger_windows_service_action(&mut self, install: bool, cx: &mut Context<Self>) {
        self.sync_inputs_to_config(cx);
        let flag = if install {
            "--install-service"
        } else {
            "--uninstall-service"
        };
        match launch_windows_service_uac(flag) {
            Ok(()) => {
                self.status_message = if install {
                    "Launched UAC installer for RelayDeskService — click Refresh Status once done."
                        .to_string()
                } else {
                    "Launched UAC uninstaller for RelayDeskService — click Refresh Status once done."
                        .to_string()
                };
            }
            Err(e) => {
                self.status_message = format!("Service action failed: {e}");
            }
        }
        cx.notify();
    }

    fn refresh_service_status(&mut self, cx: &mut Context<Self>) {
        self.service_managed = is_windows_service_running();
        if self.service_managed {
            self.host_runtime.stop();
            self.host_enabled = false;
            self.config_path = AppConfig::shared_service_path();
            self.status_message = "RelayDeskService is active (Lock/UAC ready).".to_string();
        } else {
            self.status_message = "RelayDeskService is not running.".to_string();
        }
        cx.notify();
    }

    fn sync_inputs_to_config(&mut self, cx: &App) {
        let host = self.server_input.read(cx).value().to_string();
        if let Some((normalized_host, use_tls)) = ServerEndpoint::parse_user_input(&host) {
            self.config.server_host = normalized_host;
            self.config.use_tls = use_tls;
        }
        self.config.username = self.username_input.read(cx).value().trim().to_string();
        let proxy = self.proxy_input.read(cx).value().trim().to_string();
        self.config.http_proxy = (!proxy.is_empty()).then_some(proxy);

        let dev_name = self.device_name_input.read(cx).value().trim().to_string();
        if !dev_name.is_empty() {
            self.config.device_name = dev_name;
        }
        let pin = self.direct_pin_input.read(cx).value().trim().to_string();
        self.config.direct_token = (!pin.is_empty()).then_some(pin);
        if let Err(e) = self.config.save(&self.config_path) {
            self.status_message = format!(
                "Failed to save config ({}): {e}",
                self.config_path.display()
            );
        }
    }

    fn cycle_codec_preference(&mut self, cx: &mut Context<Self>) {
        self.config.codec_preference = self.config.codec_preference.next();
        if let Err(e) = self.config.save(&self.config_path) {
            self.status_message = format!("Failed to save codec preference: {e}");
        } else if self.service_managed {
            match reload_windows_service() {
                Ok(()) => {
                    self.status_message = format!(
                        "Codec set to {} (service reloaded)",
                        self.config.codec_preference.label()
                    );
                }
                Err(e) => {
                    self.status_message = format!(
                        "Codec set to {} (service reload failed: {e})",
                        self.config.codec_preference.label()
                    );
                }
            }
        } else {
            self.status_message = format!("Video codec: {}", self.config.codec_preference.label());
            if self.host_enabled {
                self.restart_host();
            }
        }
        cx.notify();
    }

    fn current_endpoint(&self) -> ServerEndpoint {
        ServerEndpoint {
            host: self.config.server_host.clone(),
            use_tls: self.config.use_tls,
            http_proxy: self.config.http_proxy.clone(),
        }
    }

    fn login(&mut self, cx: &mut Context<Self>) {
        self.sync_inputs_to_config(cx);
        let username = self.config.username.clone();
        let password = self.password_input.read(cx).value().to_string();
        let endpoint = self.current_endpoint();
        let rt = Arc::clone(&self.rt);
        self.status_message = format!("Signing in to {}...", endpoint.host);
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let res = rt
                .spawn(async move {
                    let api = RelayApiClient::new(endpoint)?;
                    api.login(&username, &password).await
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(Ok(resp)) => {
                        this.config.auth_token = Some(resp.token);
                        this.config.username = resp.username;
                        if let Err(e) = this.config.save(&this.config_path) {
                            this.status_message = format!(
                                "Signed in, but failed to save config (run as Admin if service is active): {e}"
                            );
                        } else if this.service_managed {
                            match reload_windows_service() {
                                Ok(()) => {
                                    this.status_message = format!(
                                        "Signed in as {} (Windows Service reloaded)",
                                        this.config.username
                                    );
                                }
                                Err(e) => {
                                    this.status_message = format!(
                                        "Signed in as {} (service reload warning: {e})",
                                        this.config.username
                                    );
                                }
                            }
                        } else {
                            this.status_message = format!("Signed in as {}", this.config.username);
                            if this.host_enabled {
                                this.restart_host();
                            }
                        }
                        this.refresh_relay_devices(cx);
                    }
                    Ok(Err(e)) => {
                        this.status_message = format!("Login failed: {e}");
                    }
                    Err(e) => {
                        this.status_message = format!("Login task failed: {e}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn refresh_relay_devices(&mut self, cx: &mut Context<Self>) {
        let Some(token) = self.config.auth_token.clone() else {
            self.status_message = "Sign in first to list relay devices.".to_string();
            cx.notify();
            return;
        };
        let endpoint = self.current_endpoint();
        let rt = Arc::clone(&self.rt);

        cx.spawn(async move |weak, cx| {
            let res = rt
                .spawn(async move {
                    let api = RelayApiClient::new(endpoint)?;
                    api.list_devices(&token).await
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(Ok(devs)) => {
                        this.status_message = format!("{} online relay device(s)", devs.len());
                        this.relay_devices = devs;
                    }
                    Ok(Err(e)) => {
                        this.status_message = format!("Refresh failed: {e}");
                    }
                    Err(e) => {
                        this.status_message = format!("Refresh task failed: {e}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn scan_lan(&mut self, cx: &mut Context<Self>) {
        let self_id = self.config.device_id.clone();
        let rt = Arc::clone(&self.rt);
        self.status_message = "Scanning local network...".to_string();
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let res = rt
                .spawn(async move { scan_lan_peers(&self_id, Duration::from_millis(900)).await })
                .await;

            let _ = weak.update(cx, |this, cx| {
                match res {
                    Ok(Ok(peers)) => {
                        this.status_message = format!("Found {} LAN peer(s)", peers.len());
                        this.lan_peers = peers;
                    }
                    Ok(Err(e)) => {
                        this.status_message = format!("LAN scan failed: {e}");
                    }
                    Err(e) => {
                        this.status_message = format!("LAN scan task failed: {e}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_host(&mut self, enable: bool, cx: &mut Context<Self>) {
        if self.service_managed {
            self.status_message =
                "Host is managed by RelayDeskService (use --uninstall-service to disable)."
                    .to_string();
            cx.notify();
            return;
        }
        self.sync_inputs_to_config(cx);
        self.host_enabled = enable;
        if enable {
            self.restart_host();
        } else {
            self.host_runtime.stop();
            self.status_message = "Host sharing stopped.".to_string();
        }
        cx.notify();
    }

    fn restart_host(&mut self) {
        let server = (!self.config.server_host.is_empty()).then(|| self.current_endpoint());
        let cfg = HostConfig {
            device_id: self.config.device_id.clone(),
            device_name: self.config.device_name.clone(),
            server,
            auth_token: self.config.auth_token.clone(),
            direct_port: self.config.direct_port,
            direct_token: self.config.direct_token.clone(),
            encoder_cfg: EncoderConfig {
                bitrate_bps: self.config.bitrate_bps,
                max_fps: self.config.max_fps as f32,
                skip_identical_frames: true,
                preference: self.config.codec_preference,
            },
            enable_lan_discovery: true,
            advertise_lan: true,
        };
        match self.host_runtime.start(cfg) {
            Ok(()) => {
                self.status_message = format!(
                    "Host active on LAN port {} (and relay if signed in)",
                    self.config.direct_port
                );
            }
            Err(e) => {
                self.host_enabled = false;
                self.status_message = format!("Failed to start host: {e}");
            }
        }
    }

    fn open_session_tab(
        &mut self,
        target_key: String,
        initial_title: String,
        handle: relaydesk_core::viewer::ViewerHandle,
        rx: tokio::sync::mpsc::Receiver<relaydesk_core::viewer::ViewerEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.deactivate_current_session(cx);
        let tab_id = self.next_session_id;
        self.next_session_id += 1;

        let parent_title = cx.entity().downgrade();
        let parent_close = cx.entity().downgrade();
        let viewer = cx.new(|cx| {
            RemoteViewerView::new(
                handle,
                rx,
                move |new_title, cx| {
                    let _ = parent_title.update(cx, |app, cx| {
                        if let Some(tab) = app.sessions.iter_mut().find(|t| t.id == tab_id) {
                            tab.title = new_title;
                            cx.notify();
                        }
                    });
                },
                move |window, cx| {
                    let _ = parent_close.update(cx, |app, cx| {
                        // Viewer already ran cleanup before invoking `on_close`.
                        app.close_session_tab(tab_id, false, window, cx);
                    });
                },
                window,
                cx,
            )
        });

        self.sessions.push(SessionTab {
            id: tab_id,
            target_key,
            title: initial_title,
            viewer,
        });
        self.active_tab = ActiveTab::Session(tab_id);
        cx.notify();
    }

    fn deactivate_current_session(&mut self, cx: &mut Context<Self>) {
        if let ActiveTab::Session(cur_id) = self.active_tab {
            if let Some(tab) = self.sessions.iter().find(|t| t.id == cur_id) {
                tab.viewer.update(cx, |v, _| v.on_tab_deactivated());
            }
        }
    }

    fn switch_tab(&mut self, next: ActiveTab, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_tab == next {
            return;
        }
        self.deactivate_current_session(cx);
        self.active_tab = next;
        if let ActiveTab::Session(id) = next {
            if let Some(tab) = self.sessions.iter().find(|t| t.id == id) {
                tab.viewer
                    .update(cx, |v, cx| v.on_tab_activated(window, cx));
            }
        }
        cx.notify();
    }

    fn close_session_tab(
        &mut self,
        tab_id: u64,
        run_cleanup: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pos) = self.sessions.iter().position(|t| t.id == tab_id) else {
            return;
        };
        let removed = self.sessions.remove(pos);
        if run_cleanup {
            removed.viewer.update(cx, |v, cx| v.cleanup(window, cx));
        }
        if self.active_tab == ActiveTab::Session(tab_id) {
            if let Some(next_tab) = self
                .sessions
                .get(pos)
                .or_else(|| pos.checked_sub(1).and_then(|i| self.sessions.get(i)))
            {
                let next_id = next_tab.id;
                let viewer = next_tab.viewer.clone();
                self.active_tab = ActiveTab::Session(next_id);
                viewer.update(cx, |v, cx| v.on_tab_activated(window, cx));
            } else {
                self.active_tab = ActiveTab::Home;
            }
        }
        self.status_message = format!("Closed session: {}", removed.title);
        cx.notify();
    }

    fn toggle_saved_favorite(&mut self, key: &str, cx: &mut Context<Self>) {
        let fav = self.config.toggle_favorite(key);
        let _ = self.config.save(&self.config_path);
        self.status_message = if fav {
            "Pinned device to favorites.".to_string()
        } else {
            "Removed device from favorites.".to_string()
        };
        cx.notify();
    }

    fn remove_saved_device(&mut self, key: &str, cx: &mut Context<Self>) {
        self.config.remove_saved_device(key);
        let _ = self.config.save(&self.config_path);
        self.status_message = "Removed device from history.".to_string();
        cx.notify();
    }

    fn connect_saved_device(
        &mut self,
        dev: SavedDevice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match dev.kind {
            SavedDeviceKind::Relay { device_id } => {
                self.connect_relay_device(device_id, window, cx);
            }
            SavedDeviceKind::DirectLan { ip, port, pin } => {
                self.connect_direct(ip, port, pin, window, cx);
            }
        }
    }

    fn connect_relay_device(&mut self, device_id: String, window: &mut Window, cx: &mut Context<Self>) {
        let target_key = format!("relay:{device_id}");
        if let Some(existing) = self.sessions.iter().find(|t| t.target_key == target_key) {
            let id = existing.id;
            self.switch_tab(ActiveTab::Session(id), window, cx);
            return;
        }

        let Some(token) = self.config.auth_token.clone() else {
            self.status_message = "Sign in first.".to_string();
            cx.notify();
            return;
        };
        let (initial_title, initial_os) = self
            .relay_devices
            .iter()
            .find(|d| d.device_id == device_id)
            .map(|d| (d.name.clone(), d.os.clone()))
            .or_else(|| {
                self.config
                    .saved_devices
                    .iter()
                    .find(|d| d.key == target_key)
                    .map(|d| (d.display_name().to_string(), d.os.clone()))
            })
            .unwrap_or_else(|| (device_id.clone(), String::new()));

        self.config.record_connection(
            target_key.clone(),
            initial_title.clone(),
            initial_os,
            SavedDeviceKind::Relay {
                device_id: device_id.clone(),
            },
        );
        let _ = self.config.save(&self.config_path);

        let endpoint = self.current_endpoint();
        let codec_pref = self.config.codec_preference;
        let target = ConnectTarget::Relay {
            endpoint,
            auth_token: token,
            target_device_id: device_id,
        };
        let (handle, rx) = {
            let _guard = self.rt.enter();
            ViewerSession::connect_managed(target, codec_pref)
        };
        self.status_message = format!("Connecting to {initial_title}...");
        self.open_session_tab(target_key, initial_title, handle, rx, window, cx);
    }

    fn connect_direct(&mut self, ip: String, port: u16, pin: String, window: &mut Window, cx: &mut Context<Self>) {
        let target_key = format!("lan:{ip}:{port}");
        if let Some(existing) = self.sessions.iter().find(|t| t.target_key == target_key) {
            let id = existing.id;
            self.switch_tab(ActiveTab::Session(id), window, cx);
            return;
        }

        let (initial_title, initial_os) = self
            .lan_peers
            .iter()
            .find(|p| p.ip == ip && p.direct_port == port)
            .map(|p| (p.name.clone(), p.os.clone()))
            .or_else(|| {
                self.config
                    .saved_devices
                    .iter()
                    .find(|d| d.key == target_key)
                    .map(|d| (d.display_name().to_string(), d.os.clone()))
            })
            .unwrap_or_else(|| (format!("{ip}:{port}"), String::new()));

        self.config.record_connection(
            target_key.clone(),
            initial_title.clone(),
            initial_os,
            SavedDeviceKind::DirectLan {
                ip: ip.clone(),
                port,
                pin: pin.clone(),
            },
        );
        let _ = self.config.save(&self.config_path);

        let codec_pref = self.config.codec_preference;
        let target = ConnectTarget::DirectLan {
            ip: ip.clone(),
            port,
            direct_token: pin,
        };
        let (handle, rx) = {
            let _guard = self.rt.enter();
            ViewerSession::connect_managed(target, codec_pref)
        };
        self.status_message = format!("Connecting directly to {ip}:{port}...");
        self.open_session_tab(target_key, initial_title, handle, rx, window, cx);
    }

    fn render_tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let secondary_bg = cx.theme().secondary;
        let border_col = cx.theme().border;
        let home_active = self.active_tab == ActiveTab::Home;

        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .px_3()
            .py_1()
            .bg(secondary_bg)
            .border_b_1()
            .border_color(border_col)
            .child(
                {
                    let btn = Button::new("tab-home")
                        .label(format!("Devices ({})", self.sessions.len()));
                    if home_active { btn.primary() } else { btn }
                }
                .on_click(cx.listener(|this, _, window, cx| {
                    this.switch_tab(ActiveTab::Home, window, cx);
                })),
            )
            .children(self.sessions.iter().enumerate().map(|(idx, tab)| {
                let id = tab.id;
                let is_active = self.active_tab == ActiveTab::Session(id);
                let title = tab.title.clone();
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        {
                            let btn = Button::new(("tab-session", idx)).label(title);
                            if is_active { btn.primary() } else { btn }
                        }
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.switch_tab(ActiveTab::Session(id), window, cx);
                        })),
                    )
                    .child(
                        Button::new(("tab-close", idx))
                            .label("×")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.close_session_tab(id, true, window, cx);
                            })),
                    )
            }))
    }
}

impl Render for RelayDeskApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let show_tabs = !self.sessions.is_empty();
        if let ActiveTab::Session(active_id) = self.active_tab {
            if let Some(tab) = self.sessions.iter().find(|t| t.id == active_id) {
                let viewer = tab.viewer.clone();
                return div()
                    .flex()
                    .flex_col()
                    .size_full()
                    .child(self.render_tab_bar(cx))
                    .child(div().flex_1().size_full().overflow_hidden().child(viewer))
                    .into_any_element();
            }
        }

        let bg_color = cx.theme().background;
        let fg_color = cx.theme().foreground;
        let border_color = cx.theme().border;
        let host_status_text = if self.service_managed {
            format!(
                "Host: Windows Service Active (Lock/UAC Ready) | LAN :{}",
                self.config.direct_port
            )
        } else {
            match self.host_runtime.status() {
                HostStatus::Stopped => "Host Stopped".to_string(),
                HostStatus::Running {
                    direct_port,
                    relay_connected,
                    active_sessions,
                } => format!(
                    "Host Active | LAN :{direct_port} | Relay: {} | Sessions: {active_sessions}",
                    if relay_connected { "Online" } else { "Offline" }
                ),
            }
        };

        let self_device_id = self.config.device_id.clone();
        let search_query = self.search_input.read(cx).value().trim().to_string();
        let search_lower = search_query.to_ascii_lowercase();
        let filtered_saved: Vec<SavedDevice> = self
            .config
            .saved_devices
            .iter()
            .filter(|d| d.matches_query(&search_query))
            .cloned()
            .collect();
        let filtered_relay: Vec<DeviceInfo> = self
            .relay_devices
            .iter()
            .filter(|d| {
                search_lower.is_empty()
                    || d.name.to_ascii_lowercase().contains(&search_lower)
                    || d.device_id.to_ascii_lowercase().contains(&search_lower)
                    || d.os.to_ascii_lowercase().contains(&search_lower)
            })
            .cloned()
            .collect();

        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(bg_color)
            .text_color(fg_color)
            .children(show_tabs.then(|| self.render_tab_bar(cx)))
            .child(
                // Top Header Bar
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(border_color)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .child(Label::new("RelayDesk").text_lg().font_semibold())
                            .child(Label::new(host_status_text).text_xs()),
                    )
                    .child(
                        Switch::new("host-toggle")
                            .checked(self.service_managed || self.host_enabled)
                            .disabled(self.service_managed)
                            .label(if self.service_managed {
                                "Managed by Windows Service"
                            } else {
                                "Allow Remote Control"
                            })
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.toggle_host(*checked, cx);
                            })),
                    ),
            )
            .child(
                // Main Two-Column Body
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .size_full()
                    .overflow_hidden()
                    .child(
                        // Left Column: Relay Server & Host Settings
                        div()
                            .flex()
                            .flex_col()
                            .w(px(340.0))
                            .p_4()
                            .gap_2()
                            .border_r_1()
                            .border_color(border_color)
                            .child(Label::new("Relay Server (HTTPS / WSS)").font_semibold())
                            .child(Label::new("Server Address (host or host:port)").text_xs())
                            .child(Input::new(&self.server_input))
                            .child(Label::new("Username").text_xs())
                            .child(Input::new(&self.username_input))
                            .child(Label::new("Password").text_xs())
                            .child(Input::new(&self.password_input).mask_toggle())
                            .child(Label::new("HTTP Proxy (Optional)").text_xs())
                            .child(Input::new(&self.proxy_input))
                            .child(Label::new("This Device Name").text_xs())
                            .child(Input::new(&self.device_name_input))
                            .child(Label::new("LAN Direct PIN").text_xs())
                            .child(Input::new(&self.direct_pin_input))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .pt_1()
                                    .child(Label::new("Video Codec (H.264)").text_xs())
                                    .child(
                                        Button::new("btn-codec")
                                            .label(self.config.codec_preference.label())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.cycle_codec_preference(cx);
                                            })),
                                    ),
                            )
                            .children(self.tray_active.then(|| {
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(Label::new("Close to System Tray").text_xs())
                                    .child(
                                        Button::new("btn-tray-toggle")
                                            .label(if self.config.minimize_to_tray {
                                                "ON"
                                            } else {
                                                "OFF"
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.toggle_minimize_to_tray(cx);
                                            })),
                                    )
                            }))
                            .children(supports_windows_service_controls().then(|| {
                                let installed = self.service_managed;
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_1()
                                    .child(Label::new("Windows Service").text_xs())
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .gap_1()
                                            .child(
                                                Button::new("btn-win-svc")
                                                    .label(if installed {
                                                        "Uninstall (UAC)"
                                                    } else {
                                                        "Install (UAC)"
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.trigger_windows_service_action(
                                                            !installed, cx,
                                                        );
                                                    })),
                                            )
                                            .child(
                                                Button::new("btn-win-svc-check")
                                                    .label("Check")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.refresh_service_status(cx);
                                                    })),
                                            ),
                                    )
                            }))
                            .child(
                                Button::new("btn-login")
                                    .primary()
                                    .label("Sign In & Save")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.login(cx);
                                    })),
                            ),
                    )
                    .child(
                        // Right Column: Search, Recent & Favorites, Online Relay Devices, Direct LAN
                        div()
                            .id("devices-pane-scroll")
                            .flex()
                            .flex_col()
                            .flex_1()
                            .h_full()
                            .overflow_y_scroll()
                            .p_4()
                            .gap_4()
                            .child(Input::new(&self.search_input))
                            .children((!filtered_saved.is_empty()).then(|| {
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(Label::new("Recent & Favorites").font_semibold())
                                    .children(filtered_saved.into_iter().enumerate().map(|(idx, dev)| {
                                        let key_fav = dev.key.clone();
                                        let key_del = dev.key.clone();
                                        let is_open = self
                                            .sessions
                                            .iter()
                                            .any(|t| t.target_key == dev.key);
                                        let title = dev.display_name().to_string();
                                        let subtitle = match &dev.kind {
                                            SavedDeviceKind::Relay { device_id } => {
                                                let online = self
                                                    .relay_devices
                                                    .iter()
                                                    .any(|r| r.device_id == *device_id);
                                                format!(
                                                    "Relay | {} | {}",
                                                    if dev.os.is_empty() { "-" } else { &dev.os },
                                                    if online { "Online" } else { "Offline / Saved" }
                                                )
                                            }
                                            SavedDeviceKind::DirectLan { ip, port, .. } => {
                                                format!("LAN | {ip}:{port}")
                                            }
                                        };
                                        let is_fav = dev.favorite;
                                        let dev_conn = dev.clone();
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .p_3()
                                            .rounded_md()
                                            .border_1()
                                            .border_color(border_color)
                                            .gap_2()
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        {
                                                            let btn = Button::new(("saved-fav", idx))
                                                                .label(if is_fav { "★" } else { "☆" });
                                                            if is_fav { btn.primary() } else { btn }
                                                        }
                                                        .on_click(cx.listener(move |this, _, _, cx| {
                                                            this.toggle_saved_favorite(&key_fav, cx);
                                                        })),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_col()
                                                            .child(Label::new(title).font_semibold())
                                                            .child(Label::new(subtitle).text_xs()),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .gap_1()
                                                    .child(
                                                        Button::new(("saved-conn", idx))
                                                            .primary()
                                                            .label(if is_open { "Switch" } else { "Connect" })
                                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                                this.connect_saved_device(dev_conn.clone(), window, cx);
                                                            })),
                                                    )
                                                    .child(
                                                        Button::new(("saved-del", idx))
                                                            .label("×")
                                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                                this.remove_saved_device(&key_del, cx);
                                                            })),
                                                    ),
                                            )
                                    }))
                            }))
                            .child(
                                // Online Relay Devices
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .child(Label::new("My Devices (Auto LAN / WSS Relay)").font_semibold())
                                            .child(
                                                Button::new("btn-refresh-relay")
                                                    .label("Refresh")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.refresh_relay_devices(cx);
                                                    })),
                                            ),
                                    )
                                    .children(if filtered_relay.is_empty() {
                                        vec![
                                            div()
                                                .p_3()
                                                .rounded_md()
                                                .border_1()
                                                .border_color(border_color)
                                                .child(Label::new("No matching online devices.").text_sm())
                                                .into_any_element(),
                                        ]
                                    } else {
                                        filtered_relay
                                            .iter()
                                            .enumerate()
                                            .map(|(idx, dev)| {
                                                let dev_id = dev.device_id.clone();
                                                let is_self = dev_id == self_device_id;
                                                let target_key = format!("relay:{dev_id}");
                                                let is_open = self
                                                    .sessions
                                                    .iter()
                                                    .any(|t| t.target_key == target_key);
                                                let subtitle = format!(
                                                    "{} | LAN: {:?}",
                                                    dev.os, dev.lan_addrs
                                                );
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .justify_between()
                                                    .p_3()
                                                    .rounded_md()
                                                    .border_1()
                                                    .border_color(border_color)
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_col()
                                                            .child(Label::new(dev.name.clone()).font_semibold())
                                                            .child(Label::new(subtitle).text_xs()),
                                                    )
                                                    .child(
                                                        Button::new(("connect-relay", idx))
                                                            .primary()
                                                            .disabled(is_self)
                                                            .label(if is_self {
                                                                "This PC"
                                                            } else if is_open {
                                                                "Switch"
                                                            } else {
                                                                "Connect"
                                                            })
                                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                                this.connect_relay_device(dev_id.clone(), window, cx);
                                                            })),
                                                    )
                                                    .into_any_element()
                                            })
                                            .collect()
                                    }),
                            )
                            .child(
                                // LAN Discovery & Direct IP (Zero-Relay)
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .child(Label::new("LAN Direct (No Relay Server Needed)").font_semibold())
                                            .child(
                                                Button::new("btn-scan-lan")
                                                    .label("Scan LAN")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.scan_lan(cx);
                                                    })),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .child(div().flex_1().child(Input::new(&self.manual_ip_input)))
                                            .child(div().w(px(160.0)).child(Input::new(&self.manual_pin_input)))
                                            .child(
                                                Button::new("btn-connect-manual")
                                                    .label("Direct Connect")
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        let raw = this.manual_ip_input.read(cx).value().trim().to_string();
                                                        let pin = this.manual_pin_input.read(cx).value().trim().to_string();
                                                        let (ip, port) = match raw.rsplit_once(':') {
                                                            Some((h, p)) => (
                                                                h.to_string(),
                                                                p.parse::<u16>().unwrap_or(21121),
                                                            ),
                                                            None => (raw, 21121),
                                                        };
                                                        if !ip.is_empty() {
                                                            this.connect_direct(ip, port, pin, window, cx);
                                                        }
                                                    })),
                                            ),
                                    )
                                    .children(self.lan_peers.iter().enumerate().map(|(idx, peer)| {
                                        let ip = peer.ip.clone();
                                        let port = peer.direct_port;
                                        let info = format!("{} | {}:{}", peer.os, peer.ip, peer.direct_port);
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .p_3()
                                            .rounded_md()
                                            .border_1()
                                            .border_color(border_color)
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .child(Label::new(peer.name.clone()).font_semibold())
                                                    .child(Label::new(info).text_xs()),
                                            )
                                            .child(
                                                Button::new(("connect-lan", idx))
                                                    .label("Connect LAN")
                                                    .on_click(cx.listener(move |this, _, window, cx| {
                                                        let pin = this.manual_pin_input.read(cx).value().trim().to_string();
                                                        this.connect_direct(ip.clone(), port, pin, window, cx);
                                                    })),
                                            )
                                            .into_any_element()
                                    })),
                            ),
                    ),
            )
            .child(
                // Footer status bar
                div()
                    .px_4()
                    .py_2()
                    .border_t_1()
                    .border_color(border_color)
                    .child(Label::new(self.status_message.clone()).text_xs()),
            )
            .into_any_element()
    }
}
