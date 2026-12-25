use crate::i18n::Tr;
use crate::tray::{SystemTray, TrayAction};
use crate::video_canvas::RemoteViewerView;
use gpui_kit::{
    assets::IconName,
    base::{Disableable, StyledExt},
    component::{
        ActiveTheme, Icon, Sizable, Theme, ThemeMode,
        button::{Button, ButtonVariants},
        input::{Input, InputEvent, InputState},
        label::Label,
        switch::Switch,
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
        lan::{DiscoveredLanPeer, local_lan_ipv4s, scan_lan_peers},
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

fn running_windows_service_config_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        relaydesk_core::platform::windows_service::running_service_config_path()
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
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

fn is_windows_vdd_installed() -> bool {
    #[cfg(target_os = "windows")]
    {
        relaydesk_core::platform::windows_vdd::is_vdd_driver_installed()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

fn active_windows_vdd_count() -> usize {
    #[cfg(target_os = "windows")]
    {
        relaydesk_core::platform::windows_vdd::active_virtual_monitor_count()
    }
    #[cfg(not(target_os = "windows"))]
    {
        0
    }
}

#[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
fn launch_windows_vdd_uac(flag: &str) -> anyhow::Result<()> {
    #[cfg(target_os = "windows")]
    {
        relaydesk_core::platform::windows_vdd::launch_elevated_vdd_action(flag)
    }
    #[cfg(not(target_os = "windows"))]
    {
        anyhow::bail!("Windows Virtual Display is only supported on Windows")
    }
}

fn plug_windows_vdd(plug_in: bool) -> anyhow::Result<()> {
    #[cfg(target_os = "windows")]
    {
        if plug_in {
            relaydesk_core::platform::windows_vdd::plug_in_virtual_monitor()
        } else {
            relaydesk_core::platform::windows_vdd::plug_out_virtual_monitor()
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = plug_in;
        anyhow::bail!("Windows Virtual Display is only supported on Windows")
    }
}

fn os_icon(os: &str) -> IconName {
    match os.trim().to_ascii_lowercase().as_str() {
        "linux" => IconName::Terminal,
        "macos" | "darwin" => IconName::Laptop,
        _ => IconName::Monitor,
    }
}

/// Snapshot of theme colors copied out of `cx.theme()` so helper render methods can
/// accept `cx: &mut Context<Self>` freely without borrow conflicts.
#[derive(Clone, Copy)]
struct Palette {
    bg: Hsla,
    fg: Hsla,
    muted: Hsla,
    muted_fg: Hsla,
    secondary: Hsla,
    border: Hsla,
    primary: Hsla,
    primary_fg: Hsla,
    success: Hsla,
    warning: Hsla,
    danger: Hsla,
    tab_bar: Hsla,
    tab_active: Hsla,
}

impl Palette {
    fn from_theme(theme: &Theme) -> Self {
        Self {
            bg: theme.background,
            fg: theme.foreground,
            muted: theme.muted,
            muted_fg: theme.muted_foreground,
            secondary: theme.secondary,
            border: theme.border,
            primary: theme.primary,
            primary_fg: theme.primary_foreground,
            success: theme.success,
            warning: theme.warning,
            danger: theme.danger,
            tab_bar: theme.tab_bar,
            tab_active: theme.tab_active,
        }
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
    local_lan_ip: Option<String>,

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
    _password_enter_sub: Subscription,
    _manual_ip_enter_sub: Subscription,
    _manual_pin_enter_sub: Subscription,

    // UI state
    lan_only_mode: bool,
    show_settings: bool,
    show_direct_bar: bool,
    show_login_advanced: bool,
    logging_in: bool,
    scanning_lan: bool,
    refreshing_devices: bool,
    login_error: Option<String>,
    lan_connect_hint: Option<(bool, String)>,
    copied_lan_hint: bool,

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
        let tr = Tr(config.language);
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
        let local_lan_ip = local_lan_ipv4s().into_iter().next();

        let server_display = if config.use_tls || config.server_host.is_empty() {
            config.server_host.clone()
        } else {
            format!("http://{}", config.server_host)
        };
        let server_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr.server_placeholder())
                .default_value(server_display)
        });
        let username_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr.username())
                .default_value(config.username.clone())
        });
        let password_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr.password())
                .masked(true)
        });
        let proxy_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr.http_proxy_placeholder())
                .default_value(config.http_proxy.clone().unwrap_or_default())
        });
        let device_name_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr.device_name_placeholder())
                .default_value(config.device_name.clone())
        });
        let direct_pin_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(tr.lan_pin_placeholder())
                .default_value(config.direct_token.clone().unwrap_or_default())
        });
        let manual_ip_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr.direct_ip_placeholder())
        });
        let manual_pin_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr.direct_pin_placeholder())
        });
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(tr.search_placeholder())
        });

        let password_enter_sub =
            cx.subscribe_in(&password_input, window, |this, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) && !this.logging_in {
                    this.login(cx);
                }
            });
        let manual_ip_enter_sub = cx.subscribe_in(
            &manual_ip_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.connect_manual_direct(window, cx);
                }
            },
        );
        let manual_pin_enter_sub = cx.subscribe_in(
            &manual_pin_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.connect_manual_direct(window, cx);
                }
            },
        );

        let service_managed = is_windows_service_running();
        let status_message = if service_managed {
            tr.service_active_badge().to_string()
        } else if config.auth_token.is_some() {
            tr.signed_in_as(&config.username, &config.server_host)
        } else {
            tr.welcome_subtitle().to_string()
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

        let has_saved_lan = config
            .saved_devices
            .iter()
            .any(|d| matches!(d.kind, SavedDeviceKind::DirectLan { .. }));
        let show_login_advanced = config.http_proxy.is_some();
        let lan_only_mode =
            config.auth_token.is_none() && (has_saved_lan || matches!(auto_connect, Some(AutoConnect::Lan { .. })));

        let mut app = Self {
            rt,
            config_path,
            config,
            host_runtime,
            host_enabled: false,
            service_managed,
            local_lan_ip,
            server_input,
            username_input,
            password_input,
            proxy_input,
            device_name_input,
            direct_pin_input,
            manual_ip_input,
            manual_pin_input,
            search_input,
            _password_enter_sub: password_enter_sub,
            _manual_ip_enter_sub: manual_ip_enter_sub,
            _manual_pin_enter_sub: manual_pin_enter_sub,
            lan_only_mode,
            show_settings: false,
            show_direct_bar: false,
            show_login_advanced,
            logging_in: false,
            scanning_lan: false,
            refreshing_devices: false,
            login_error: None,
            lan_connect_hint: None,
            copied_lan_hint: false,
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

    fn tr(&self) -> Tr {
        Tr(self.config.language)
    }

    fn is_signed_in(&self) -> bool {
        self.config.auth_token.is_some()
    }

    fn lan_endpoint_display(&self) -> String {
        match &self.local_lan_ip {
            Some(ip) => format!("{ip}:{}", self.config.direct_port),
            None => format!(":{}", self.config.direct_port),
        }
    }

    fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.config.dark_mode = !self.config.dark_mode;
        Theme::change(
            if self.config.dark_mode {
                ThemeMode::Dark
            } else {
                ThemeMode::Light
            },
            Some(window),
            cx,
        );
        let _ = self.config.save(&self.config_path);
        cx.notify();
    }

    fn toggle_language(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.config.language = self.config.language.toggle();
        let tr = self.tr();
        let _ = self.config.save(&self.config_path);
        self.server_input.update(cx, |s, cx| {
            s.set_placeholder(tr.server_placeholder(), window, cx);
        });
        self.username_input.update(cx, |s, cx| {
            s.set_placeholder(tr.username(), window, cx);
        });
        self.password_input.update(cx, |s, cx| {
            s.set_placeholder(tr.password(), window, cx);
        });
        self.proxy_input.update(cx, |s, cx| {
            s.set_placeholder(tr.http_proxy_placeholder(), window, cx);
        });
        self.device_name_input.update(cx, |s, cx| {
            s.set_placeholder(tr.device_name_placeholder(), window, cx);
        });
        self.direct_pin_input.update(cx, |s, cx| {
            s.set_placeholder(tr.lan_pin_placeholder(), window, cx);
        });
        self.manual_ip_input.update(cx, |s, cx| {
            s.set_placeholder(tr.direct_ip_placeholder(), window, cx);
        });
        self.manual_pin_input.update(cx, |s, cx| {
            s.set_placeholder(tr.direct_pin_placeholder(), window, cx);
        });
        self.search_input.update(cx, |s, cx| {
            s.set_placeholder(tr.search_placeholder(), window, cx);
        });
        let lang = self.config.language;
        for tab in &self.sessions {
            tab.viewer.update(cx, |v, cx| v.set_language(lang, window, cx));
        }
        self.status_message = tr.pick("界面语言已切换为简体中文", "Language switched to English").to_string();
        cx.notify();
    }

    fn copy_lan_address(&mut self, cx: &mut Context<Self>) {
        let addr = self.lan_endpoint_display();
        cx.write_to_clipboard(ClipboardItem::new_string(addr.clone()));
        self.copied_lan_hint = true;
        let tr = self.tr();
        self.status_message = if tr.is_zh() {
            format!("已复制局域网地址：{addr}")
        } else {
            format!("Copied LAN address: {addr}")
        };
        cx.notify();

        cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(2))
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.copied_lan_hint = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn save_settings_explicit(&mut self, cx: &mut Context<Self>) {
        let tr = self.tr();
        if let Err(e) = self.sync_inputs_to_config_result(cx) {
            self.status_message = if tr.is_zh() {
                format!("保存配置失败：{e}")
            } else {
                format!("Failed to save config: {e}")
            };
        } else if self.service_managed {
            match reload_windows_service() {
                Ok(()) => {
                    self.status_message = tr
                        .pick("设置已保存并热重载 Windows 服务", "Settings saved & service reloaded")
                        .to_string();
                }
                Err(e) => {
                    self.status_message = if tr.is_zh() {
                        format!("设置已保存，但重载服务失败：{e}")
                    } else {
                        format!("Settings saved, service reload failed: {e}")
                    };
                }
            }
        } else {
            if self.host_enabled {
                self.restart_host();
            }
            self.status_message = tr.pick("设置已保存", "Settings saved").to_string();
        }
        cx.notify();
    }

    fn sign_out(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tr = self.tr();
        self.config.auth_token = None;
        self.relay_devices.clear();
        self.lan_only_mode = false;
        self.show_settings = false;
        self.login_error = None;
        self.password_input.update(cx, |s, cx| {
            s.set_value("", window, cx);
        });
        let _ = self.config.save(&self.config_path);
        if self.service_managed {
            let _ = reload_windows_service();
        } else if self.host_enabled {
            self.restart_host();
        }
        self.status_message = tr.pick("已退出当前账号", "Signed out").to_string();
        cx.notify();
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

    fn toggle_minimize_to_tray(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let tr = self.tr();
        self.config.minimize_to_tray = enabled;
        self.minimize_to_tray_flag.store(enabled, Ordering::Release);
        let _ = self.config.save(&self.config_path);
        self.status_message = if enabled {
            tr.pick("关闭窗口时将最小化到系统托盘", "Closing window will minimize to system tray")
                .to_string()
        } else {
            tr.pick("关闭窗口时将直接退出 RelayDesk", "Closing window will exit RelayDesk")
                .to_string()
        };
        cx.notify();
    }

    fn toggle_privacy_blackout(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let tr = self.tr();
        self.config.privacy_blackout = enabled;
        let _ = self.config.save(&self.config_path);
        if self.service_managed {
            let _ = reload_windows_service();
        } else if self.host_enabled {
            self.restart_host();
        }
        self.status_message = if enabled {
            tr.pick(
                "已开启被控黑屏防偷窥（远程接入时生效，断开自动恢复）",
                "Privacy blackout enabled (activates during remote sessions)",
            )
            .to_string()
        } else {
            tr.pick("已关闭被控黑屏防偷窥", "Privacy blackout disabled")
                .to_string()
        };
        cx.notify();
    }

    fn toggle_virtual_display(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let tr = self.tr();
        self.config.virtual_display = enabled;
        let _ = self.config.save(&self.config_path);
        if self.service_managed {
            let _ = reload_windows_service();
        } else if self.host_enabled {
            self.restart_host();
        }
        self.status_message = if enabled {
            tr.pick(
                "已开启无头自动虚拟显示器（需已安装虚拟显示器驱动）",
                "Auto headless virtual display enabled",
            )
            .to_string()
        } else {
            tr.pick("已关闭自动虚拟显示器", "Auto headless virtual display disabled")
                .to_string()
        };
        cx.notify();
    }

    fn trigger_windows_vdd_driver(&mut self, install: bool, cx: &mut Context<Self>) {
        let tr = self.tr();
        let flag = if install {
            "--install-vdd"
        } else {
            "--uninstall-vdd"
        };
        match launch_windows_vdd_uac(flag) {
            Ok(()) => {
                self.status_message = if install {
                    tr.pick(
                        "已请求管理员权限安装虚拟显示器驱动，完成后请点击「刷新」",
                        "Launched UAC VDD driver installer — click Check once done",
                    )
                    .to_string()
                } else {
                    tr.pick(
                        "已请求管理员权限卸载虚拟显示器驱动，完成后请点击「刷新」",
                        "Launched UAC VDD driver uninstaller — click Check once done",
                    )
                    .to_string()
                };
            }
            Err(e) => {
                self.status_message = if tr.is_zh() {
                    format!("虚拟显示器驱动操作失败：{e}")
                } else {
                    format!("Virtual display driver action failed: {e}")
                };
            }
        }
        cx.notify();
    }

    fn trigger_windows_vdd_plug(&mut self, plug_in: bool, cx: &mut Context<Self>) {
        let tr = self.tr();
        match plug_windows_vdd(plug_in) {
            Ok(()) => {
                let count = active_windows_vdd_count();
                self.status_message = if tr.is_zh() {
                    if plug_in {
                        format!("已添加虚拟显示器（当前 {count} 块）")
                    } else {
                        format!("已移除虚拟显示器（当前 {count} 块）")
                    }
                } else if plug_in {
                    format!("Virtual monitor plugged in ({count} active)")
                } else {
                    format!("Virtual monitor unplugged ({count} active)")
                };
            }
            Err(e) => {
                self.status_message = if tr.is_zh() {
                    format!("虚拟显示器操作失败：{e}")
                } else {
                    format!("Virtual monitor action failed: {e}")
                };
            }
        }
        cx.notify();
    }

    fn trigger_windows_service_action(&mut self, install: bool, cx: &mut Context<Self>) {
        let tr = self.tr();
        let _ = self.sync_inputs_to_config_result(cx);
        let flag = if install {
            "--install-service"
        } else {
            "--uninstall-service"
        };
        match launch_windows_service_uac(flag) {
            Ok(()) => {
                self.status_message = if install {
                    tr.pick(
                        "已请求管理员权限安装服务，完成后请点击「刷新状态」",
                        "Launched UAC installer — click Check once complete",
                    )
                    .to_string()
                } else {
                    tr.pick(
                        "已请求管理员权限卸载服务，完成后请点击「刷新状态」",
                        "Launched UAC uninstaller — click Check once complete",
                    )
                    .to_string()
                };
            }
            Err(e) => {
                self.status_message = if tr.is_zh() {
                    format!("服务操作失败：{e}")
                } else {
                    format!("Service action failed: {e}")
                };
            }
        }
        cx.notify();
    }

    fn refresh_service_status(&mut self, cx: &mut Context<Self>) {
        let tr = self.tr();
        if let Some(service_cfg) = running_windows_service_config_path() {
            self.service_managed = true;
            self.host_runtime.stop();
            self.host_enabled = false;
            self.config_path = service_cfg;
            self.status_message = tr.service_active_badge().to_string();
        } else {
            self.service_managed = false;
            self.status_message = tr
                .pick("RelayDesk Windows 服务当前未运行", "RelayDeskService is not running")
                .to_string();
        }
        cx.notify();
    }

    fn sync_inputs_to_config_result(&mut self, cx: &App) -> anyhow::Result<()> {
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
        self.config.save(&self.config_path)
    }

    fn cycle_codec_preference(&mut self, cx: &mut Context<Self>) {
        let tr = self.tr();
        self.config.codec_preference = self.config.codec_preference.next();
        let label = tr.codec_label_value(self.config.codec_preference);
        if let Err(e) = self.config.save(&self.config_path) {
            self.status_message = format!("{e}");
        } else if self.service_managed {
            let _ = reload_windows_service();
            self.status_message = if tr.is_zh() {
                format!("编解码策略已切换为：{label}（已重载服务）")
            } else {
                format!("Video codec: {label} (service reloaded)")
            };
        } else {
            self.status_message = if tr.is_zh() {
                format!("编解码策略已切换为：{label}")
            } else {
                format!("Video codec: {label}")
            };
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
        let tr = self.tr();
        let _ = self.sync_inputs_to_config_result(cx);
        let username = self.config.username.clone();
        let password = self.password_input.read(cx).value().to_string();
        let endpoint = self.current_endpoint();

        if endpoint.host.is_empty() || username.is_empty() || password.is_empty() {
            self.login_error = Some(
                tr.pick("请填写服务器地址、用户名和密码", "Please enter server, username, and password")
                    .to_string(),
            );
            cx.notify();
            return;
        }

        let rt = Arc::clone(&self.rt);
        self.logging_in = true;
        self.login_error = None;
        self.status_message = if tr.is_zh() {
            format!("正在连接 {}...", endpoint.host)
        } else {
            format!("Signing in to {}...", endpoint.host)
        };
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let res = rt
                .spawn(async move {
                    let api = RelayApiClient::new(endpoint)?;
                    api.login(&username, &password).await
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                this.logging_in = false;
                let tr = this.tr();
                match res {
                    Ok(Ok(resp)) => {
                        this.config.auth_token = Some(resp.token);
                        this.config.username = resp.username;
                        this.lan_only_mode = false;
                        this.login_error = None;
                        if let Err(e) = this.config.save(&this.config_path) {
                            this.status_message = if tr.is_zh() {
                                format!("登录成功，但保存配置失败（服务模式下请以管理员运行）：{e}")
                            } else {
                                format!("Signed in, failed to save config: {e}")
                            };
                        } else if this.service_managed {
                            let _ = reload_windows_service();
                            this.status_message = tr.signed_in_as(&this.config.username, &this.config.server_host);
                        } else {
                            this.status_message = tr.signed_in_as(&this.config.username, &this.config.server_host);
                            if this.host_enabled {
                                this.restart_host();
                            }
                        }
                        this.refresh_relay_devices(cx);
                    }
                    Ok(Err(e)) => {
                        let msg = if tr.is_zh() {
                            format!("登录失败：{e}")
                        } else {
                            format!("Sign-in failed: {e}")
                        };
                        this.login_error = Some(msg.clone());
                        this.status_message = msg;
                    }
                    Err(e) => {
                        let msg = format!("{e}");
                        this.login_error = Some(msg.clone());
                        this.status_message = msg;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn refresh_relay_devices(&mut self, cx: &mut Context<Self>) {
        let tr = self.tr();
        let Some(token) = self.config.auth_token.clone() else {
            self.status_message = tr.not_signed_in().to_string();
            cx.notify();
            return;
        };
        let endpoint = self.current_endpoint();
        let rt = Arc::clone(&self.rt);
        self.refreshing_devices = true;
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let res = rt
                .spawn(async move {
                    let api = RelayApiClient::new(endpoint)?;
                    api.list_devices(&token).await
                })
                .await;

            let _ = weak.update(cx, |this, cx| {
                this.refreshing_devices = false;
                let tr = this.tr();
                match res {
                    Ok(Ok(devs)) => {
                        this.status_message = if tr.is_zh() {
                            format!("已同步 {} 台在线设备", devs.len())
                        } else {
                            format!("{} online device(s)", devs.len())
                        };
                        this.relay_devices = devs;
                    }
                    Ok(Err(e)) => {
                        this.status_message = if tr.is_zh() {
                            format!("刷新设备列表失败：{e}")
                        } else {
                            format!("Refresh failed: {e}")
                        };
                    }
                    Err(e) => {
                        this.status_message = format!("{e}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn scan_lan(&mut self, cx: &mut Context<Self>) {
        let tr = self.tr();
        let self_id = self.config.device_id.clone();
        let rt = Arc::clone(&self.rt);
        self.scanning_lan = true;
        self.status_message = tr
            .pick("正在扫描局域网设备...", "Scanning local network...")
            .to_string();
        cx.notify();

        cx.spawn(async move |weak, cx| {
            let res = rt
                .spawn(async move { scan_lan_peers(&self_id, Duration::from_millis(1200)).await })
                .await;

            let _ = weak.update(cx, |this, cx| {
                this.scanning_lan = false;
                let tr = this.tr();
                match res {
                    Ok(Ok(peers)) => {
                        this.status_message = if tr.is_zh() {
                            format!("扫描完成，发现 {} 台局域网设备", peers.len())
                        } else {
                            format!("Found {} LAN peer(s)", peers.len())
                        };
                        this.lan_peers = peers;
                    }
                    Ok(Err(e)) => {
                        this.status_message = if tr.is_zh() {
                            format!("局域网扫描失败：{e}")
                        } else {
                            format!("LAN scan failed: {e}")
                        };
                    }
                    Err(e) => {
                        this.status_message = format!("{e}");
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_host(&mut self, enable: bool, cx: &mut Context<Self>) {
        let tr = self.tr();
        if self.service_managed {
            self.status_message = tr.service_active_badge().to_string();
            cx.notify();
            return;
        }
        let _ = self.sync_inputs_to_config_result(cx);
        self.host_enabled = enable;
        if enable {
            self.restart_host();
        } else {
            self.host_runtime.stop();
            self.status_message = tr.host_stopped().to_string();
        }
        cx.notify();
    }

    fn restart_host(&mut self) {
        let tr = self.tr();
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
            privacy_blackout: self.config.privacy_blackout,
            virtual_display: self.config.virtual_display,
        };
        match self.host_runtime.start(cfg) {
            Ok(()) => {
                let has_pin = self
                    .config
                    .direct_token
                    .as_deref()
                    .is_some_and(|t| !t.is_empty());
                self.status_message = if !self.is_signed_in() && !has_pin {
                    if tr.is_zh() {
                        format!(
                            "已开启远程控制（端口 {}）— 请在「设置」中配置局域网 PIN 码才可被直连",
                            self.config.direct_port
                        )
                    } else {
                        format!(
                            "Host active on port {} — set a LAN PIN in Settings to allow direct connect",
                            self.config.direct_port
                        )
                    }
                } else if tr.is_zh() {
                    format!("已开启远程控制（局域网端口 {}）", self.config.direct_port)
                } else {
                    format!("Host active on LAN port {}", self.config.direct_port)
                };
            }
            Err(e) => {
                self.host_enabled = false;
                self.status_message = if tr.is_zh() {
                    format!("开启远程控制失败：{e}")
                } else {
                    format!("Failed to start host: {e}")
                };
            }
        }
    }

    fn connect_manual_direct(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tr = self.tr();
        let raw = self.manual_ip_input.read(cx).value().trim().to_string();
        let pin = self.manual_pin_input.read(cx).value().trim().to_string();
        let (ip, port) = match raw.rsplit_once(':') {
            Some((h, port_s)) => (h.to_string(), port_s.parse::<u16>().unwrap_or(21121)),
            None => (raw, 21121),
        };
        if ip.is_empty() {
            self.lan_connect_hint = Some((
                true,
                tr.pick("请输入对方局域网 IP:端口", "Please enter target IP:Port")
                    .to_string(),
            ));
            cx.notify();
            return;
        }
        if pin.is_empty() {
            self.lan_connect_hint = Some((
                true,
                tr.pick(
                    "请输入对方在「设置」中配置的局域网直连 PIN 码",
                    "Please enter the host's LAN Direct PIN (configured in host Settings)",
                )
                .to_string(),
            ));
            self.manual_pin_input
                .read(cx)
                .focus_handle(cx)
                .focus(window, cx);
            cx.notify();
            return;
        }
        self.lan_connect_hint = None;
        self.connect_direct(ip, port, pin, window, cx);
    }

    fn connect_discovered_lan_peer(
        &mut self,
        peer: DiscoveredLanPeer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tr = self.tr();
        let target_key = format!("lan:{}:{}", peer.ip, peer.direct_port);
        if let Some(existing) = self.sessions.iter().find(|t| t.target_key == target_key) {
            let id = existing.id;
            self.switch_tab(ActiveTab::Session(id), window, cx);
            return;
        }

        if !peer.pin_configured {
            let msg = if tr.is_zh() {
                format!(
                    "「{}」尚未设置局域网直连 PIN 码，请先在对方电脑的「设置」中配置 PIN 码，保存后重新扫描。",
                    peer.name
                )
            } else {
                format!(
                    "\"{}\" has no LAN PIN set yet. Configure a LAN PIN in Settings on that host and scan again.",
                    peer.name
                )
            };
            self.lan_connect_hint = Some((true, msg.clone()));
            self.status_message = msg;
            cx.notify();
            return;
        }

        let endpoint_str = format!("{}:{}", peer.ip, peer.direct_port);
        let manual_ip = self.manual_ip_input.read(cx).value().trim().to_string();
        let manual_pin = self.manual_pin_input.read(cx).value().trim().to_string();
        let saved_pin = self
            .config
            .saved_devices
            .iter()
            .find(|d| d.key == target_key)
            .and_then(|d| match &d.kind {
                SavedDeviceKind::DirectLan { pin, .. } if !pin.trim().is_empty() => {
                    Some(pin.clone())
                }
                _ => None,
            });

        let resolved_pin = if !manual_pin.is_empty() && manual_ip == endpoint_str {
            Some(manual_pin)
        } else {
            saved_pin
        };

        if let Some(pin) = resolved_pin {
            self.lan_connect_hint = None;
            self.connect_direct(peer.ip, peer.direct_port, pin, window, cx);
            return;
        }

        // Open and pre-fill the direct connect bar, then focus the PIN input for 1-step entry.
        self.show_direct_bar = true;
        self.manual_ip_input.update(cx, |state, cx| {
            state.set_value(endpoint_str, window, cx);
        });
        self.manual_pin_input.update(cx, |state, cx| {
            state.set_value("", window, cx);
        });
        self.manual_pin_input
            .read(cx)
            .focus_handle(cx)
            .focus(window, cx);
        let prompt = if tr.is_zh() {
            format!(
                "请输入「{}」的局域网 PIN 码，按回车或点击「立即连接」（连接成功后将自动记住）",
                peer.name
            )
        } else {
            format!(
                "Enter the LAN PIN for \"{}\", then press Enter or click Connect (remembered after connecting)",
                peer.name
            )
        };
        self.lan_connect_hint = Some((false, prompt.clone()));
        self.status_message = prompt;
        cx.notify();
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
        self.show_settings = false;
        let tab_id = self.next_session_id;
        self.next_session_id += 1;

        let parent_title = cx.entity().downgrade();
        let parent_close = cx.entity().downgrade();
        let lang = self.config.language;
        let viewer = cx.new(|cx| {
            RemoteViewerView::new(
                handle,
                rx,
                lang,
                move |new_title, cx| {
                    let _ = parent_title.update(cx, |app, cx| {
                        if let Some(tab) = app.sessions.iter_mut().find(|t| t.id == tab_id) {
                            tab.title = new_title;
                            cx.notify();
                        }
                    });
                },
                move |handshake_fail, window, cx| {
                    let _ = parent_close.update(cx, |app, cx| {
                        app.close_session_tab(tab_id, false, handshake_fail, window, cx);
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
        handshake_failure: Option<String>,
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
        if let Some(reason) = handshake_failure {
            if let Some(endpoint) = removed.target_key.strip_prefix("lan:") {
                // Clear any rejected PIN from saved history so the next click prompts cleanly.
                let mut changed = false;
                for dev in &mut self.config.saved_devices {
                    if dev.key == removed.target_key {
                        if let SavedDeviceKind::DirectLan { pin, .. } = &mut dev.kind {
                            if !pin.is_empty() {
                                pin.clear();
                                changed = true;
                            }
                        }
                    }
                }
                if changed {
                    let _ = self.config.save(&self.config_path);
                }
                self.show_direct_bar = true;
                self.manual_ip_input.update(cx, |state, cx| {
                    state.set_value(endpoint.to_string(), window, cx);
                });
                self.manual_pin_input.update(cx, |state, cx| {
                    state.set_value("", window, cx);
                });
                self.manual_pin_input
                    .read(cx)
                    .focus_handle(cx)
                    .focus(window, cx);
                self.lan_connect_hint = Some((true, reason.clone()));
            }
            self.status_message = reason;
        } else {
            let tr = self.tr();
            self.status_message = if tr.is_zh() {
                format!("已断开：{}", removed.title)
            } else {
                format!("Closed session: {}", removed.title)
            };
        }
        cx.notify();
    }

    fn toggle_saved_favorite(&mut self, key: &str, cx: &mut Context<Self>) {
        let tr = self.tr();
        let fav = self.config.toggle_favorite(key);
        let _ = self.config.save(&self.config_path);
        self.status_message = if fav {
            tr.pick("已置顶收藏设备", "Pinned device to favorites").to_string()
        } else {
            tr.pick("已取消收藏", "Removed from favorites").to_string()
        };
        cx.notify();
    }

    fn remove_saved_device(&mut self, key: &str, cx: &mut Context<Self>) {
        let tr = self.tr();
        self.config.remove_saved_device(key);
        let _ = self.config.save(&self.config_path);
        self.status_message = tr.pick("已从历史记录移除", "Removed from history").to_string();
        cx.notify();
    }

    fn connect_saved_device(
        &mut self,
        dev: SavedDevice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let display_name = dev.display_name().to_string();
        match dev.kind {
            SavedDeviceKind::Relay { device_id } => {
                self.connect_relay_device(device_id, window, cx);
            }
            SavedDeviceKind::DirectLan { ip, port, pin } => {
                if pin.trim().is_empty() {
                    let tr = self.tr();
                    let endpoint_str = format!("{ip}:{port}");
                    self.show_direct_bar = true;
                    self.manual_ip_input.update(cx, |state, cx| {
                        state.set_value(endpoint_str, window, cx);
                    });
                    self.manual_pin_input.update(cx, |state, cx| {
                        state.set_value("", window, cx);
                    });
                    self.manual_pin_input
                        .read(cx)
                        .focus_handle(cx)
                        .focus(window, cx);
                    let prompt = if tr.is_zh() {
                        format!(
                            "请输入「{display_name}」的局域网 PIN 码后按回车或点击「立即连接」"
                        )
                    } else {
                        format!(
                            "Enter the LAN PIN for \"{display_name}\", then press Enter or click Connect"
                        )
                    };
                    self.lan_connect_hint = Some((false, prompt.clone()));
                    self.status_message = prompt;
                    cx.notify();
                } else {
                    self.connect_direct(ip, port, pin, window, cx);
                }
            }
        }
    }

    fn connect_relay_device(
        &mut self,
        device_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target_key = format!("relay:{device_id}");
        if let Some(existing) = self.sessions.iter().find(|t| t.target_key == target_key) {
            let id = existing.id;
            self.switch_tab(ActiveTab::Session(id), window, cx);
            return;
        }

        let tr = self.tr();
        let Some(token) = self.config.auth_token.clone() else {
            self.lan_only_mode = false;
            self.status_message = tr.not_signed_in().to_string();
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
        self.status_message = if tr.is_zh() {
            format!("正在连接 {initial_title}...")
        } else {
            format!("Connecting to {initial_title}...")
        };
        self.open_session_tab(target_key, initial_title, handle, rx, window, cx);
    }

    fn connect_direct(
        &mut self,
        ip: String,
        port: u16,
        pin: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
        let tr = self.tr();
        self.status_message = if tr.is_zh() {
            format!("正在局域网直连 {ip}:{port}...")
        } else {
            format!("Connecting directly to {ip}:{port}...")
        };
        self.open_session_tab(target_key, initial_title, handle, rx, window, cx);
    }

    fn render_tab_bar(&self, p: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let tr = self.tr();
        let home_active = self.active_tab == ActiveTab::Home;

        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1p5()
            .px_3()
            .py_1p5()
            .bg(p.tab_bar)
            .border_b_1()
            .border_color(p.border)
            .child(
                {
                    let btn = Button::new("tab-home")
                        .small()
                        .icon(IconName::Monitor)
                        .label(tr.tab_devices());
                    if home_active { btn.primary() } else { btn.ghost() }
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
                    .pl_2p5()
                    .pr_1()
                    .py_0p5()
                    .gap_1p5()
                    .rounded_md()
                    .border_1()
                    .border_color(if is_active { p.primary } else { p.border })
                    .bg(if is_active { p.tab_active } else { p.bg })
                    .child(
                        div()
                            .id(("tab-session-hit", idx))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.switch_tab(ActiveTab::Session(id), window, cx);
                            }))
                            .child(
                                div()
                                    .w(px(7.0))
                                    .h(px(7.0))
                                    .rounded_full()
                                    .bg(if is_active { p.success } else { p.muted_fg }),
                            )
                            .child(
                                Label::new(title)
                                    .text_xs()
                                    .font_medium()
                                    .text_color(if is_active { p.fg } else { p.muted_fg }),
                            ),
                    )
                    .child(
                        Button::new(("tab-close", idx))
                            .ghost()
                            .xsmall()
                            .compact()
                            .icon(IconName::X)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.close_session_tab(id, true, None, window, cx);
                            })),
                    )
            }))
    }

    fn render_top_header(&self, p: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let tr = self.tr();
        let signed_in = self.is_signed_in();

        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px_5()
            .py_3()
            .bg(p.bg)
            .border_b_1()
            .border_color(p.border)
            .child(
                // Brand identity
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(30.0))
                            .h(px(30.0))
                            .rounded_lg()
                            .bg(p.primary)
                            .text_color(p.primary_fg)
                            .child(Icon::new(IconName::MonitorCloud).small()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(Label::new("RelayDesk").text_base().font_semibold()),
                    ),
            )
            .child(
                // Right quick utilities
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .child(
                        Button::new("btn-lang")
                            .ghost()
                            .small()
                            .icon(IconName::Languages)
                            .label(self.config.language.short_label())
                            .tooltip(tr.switch_lang_tip())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_language(window, cx);
                            })),
                    )
                    .child(
                        Button::new("btn-theme")
                            .ghost()
                            .small()
                            .icon(if self.config.dark_mode {
                                IconName::Sun
                            } else {
                                IconName::Moon
                            })
                            .tooltip(tr.switch_theme_tip())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_theme(window, cx);
                            })),
                    )
                    .child(
                        {
                            let btn = Button::new("btn-settings")
                                .small()
                                .icon(IconName::Settings)
                                .label(tr.settings());
                            if self.show_settings {
                                btn.primary()
                            } else {
                                btn.ghost()
                            }
                        }
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_settings = !this.show_settings;
                            cx.notify();
                        })),
                    )
                    .children(if signed_in {
                        let user = self.config.username.clone();
                        vec![
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1p5()
                                .pl_2p5()
                                .pr_1()
                                .py_0p5()
                                .rounded_md()
                                .bg(p.secondary)
                                .border_1()
                                .border_color(p.border)
                                .child(Icon::new(IconName::User).xsmall().text_color(p.muted_fg))
                                .child(Label::new(user).text_xs().font_medium())
                                .child(
                                    Button::new("btn-header-signout")
                                        .ghost()
                                        .xsmall()
                                        .compact()
                                        .icon(IconName::LogOut)
                                        .tooltip(tr.sign_out())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.sign_out(window, cx);
                                        })),
                                )
                                .into_any_element(),
                        ]
                    } else if self.lan_only_mode {
                        vec![
                            Button::new("btn-header-signin")
                                .primary()
                                .small()
                                .icon(IconName::LogIn)
                                .label(tr.sign_in())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.lan_only_mode = false;
                                    this.show_settings = false;
                                    cx.notify();
                                }))
                                .into_any_element(),
                        ]
                    } else {
                        Vec::new()
                    }),
            )
    }

    fn render_login_view(&self, p: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let tr = self.tr();
        let show_adv = self.show_login_advanced;

        div()
            .id("login-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .size_full()
            .overflow_y_scroll()
            .items_center()
            .justify_center()
            .p_6()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w(px(420.0))
                    .p_6()
                    .gap_4()
                    .rounded_xl()
                    .bg(p.bg)
                    .border_1()
                    .border_color(p.border)
                    .shadow_sm()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_2()
                            .pb_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .w(px(48.0))
                                    .h(px(48.0))
                                    .rounded_xl()
                                    .bg(p.primary)
                                    .text_color(p.primary_fg)
                                    .child(Icon::new(IconName::MonitorCloud).large()),
                            )
                            .child(Label::new(tr.sign_in()).text_xl().font_semibold())
                            .child(
                                Label::new(tr.welcome_subtitle())
                                    .text_xs()
                                    .text_color(p.muted_fg),
                            ),
                    )
                    .children(self.login_error.clone().map(|err| {
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .border_1()
                            .border_color(p.danger)
                            .bg(p.secondary)
                            .child(Icon::new(IconName::CircleAlert).small().text_color(p.danger))
                            .child(
                                div()
                                    .flex_1()
                                    .child(Label::new(err).text_xs().text_color(p.danger)),
                            )
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(Label::new(tr.server_address()).text_xs().font_medium())
                                    .child(
                                        Input::new(&self.server_input).prefix(
                                            Icon::new(IconName::Server)
                                                .xsmall()
                                                .text_color(p.muted_fg),
                                        ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(Label::new(tr.username()).text_xs().font_medium())
                                    .child(
                                        Input::new(&self.username_input).prefix(
                                            Icon::new(IconName::User)
                                                .xsmall()
                                                .text_color(p.muted_fg),
                                        ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(Label::new(tr.password()).text_xs().font_medium())
                                    .child(
                                        Input::new(&self.password_input)
                                            .prefix(
                                                Icon::new(IconName::Lock)
                                                    .xsmall()
                                                    .text_color(p.muted_fg),
                                            )
                                            .mask_toggle(),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        Button::new("btn-login-adv")
                                            .ghost()
                                            .xsmall()
                                            .icon(if show_adv {
                                                IconName::ChevronUp
                                            } else {
                                                IconName::ChevronDown
                                            })
                                            .label(tr.advanced_network())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.show_login_advanced =
                                                    !this.show_login_advanced;
                                                cx.notify();
                                            })),
                                    )
                                    .children(show_adv.then(|| {
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(
                                                Label::new(tr.http_proxy())
                                                    .text_xs()
                                                    .text_color(p.muted_fg),
                                            )
                                            .child(Input::new(&self.proxy_input))
                                    })),
                            ),
                    )
                    .child(
                        Button::new("btn-login-submit")
                            .primary()
                            .w_full()
                            .loading(self.logging_in)
                            .label(if self.logging_in {
                                tr.signing_in()
                            } else {
                                tr.sign_in_action()
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.login(cx);
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .pt_2()
                            .border_t_1()
                            .border_color(p.border)
                            .child(
                                Button::new("btn-lan-only")
                                    .ghost()
                                    .small()
                                    .icon(IconName::Wifi)
                                    .label(tr.use_lan_only())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.lan_only_mode = true;
                                        this.scan_lan(cx);
                                    })),
                            ),
                    ),
            )
    }

    fn render_this_pc_card(&self, p: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let tr = self.tr();
        let (dot_color, status_label, active_sessions) = if self.service_managed {
            (p.primary, tr.service_active_badge().to_string(), 0usize)
        } else {
            match self.host_runtime.status() {
                HostStatus::Stopped => (p.muted_fg, tr.host_stopped().to_string(), 0usize),
                HostStatus::Running {
                    relay_connected,
                    active_sessions,
                    ..
                } => {
                    let lbl = if relay_connected {
                        tr.host_running_online()
                    } else {
                        tr.host_running_lan_only()
                    };
                    (p.success, lbl.to_string(), active_sessions)
                }
            }
        };

        let is_running = self.service_managed || self.host_enabled;
        let lan_addr = self.lan_endpoint_display();
        let has_pin = self.config.direct_token.is_some();

        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_4()
            .p_4()
            .rounded_xl()
            .bg(p.secondary)
            .border_1()
            .border_color(p.border)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_3p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(42.0))
                            .h(px(42.0))
                            .rounded_lg()
                            .bg(p.bg)
                            .border_1()
                            .border_color(p.border)
                            .text_color(if is_running { p.primary } else { p.muted_fg })
                            .child(Icon::new(if is_running {
                                IconName::MonitorCheck
                            } else {
                                IconName::MonitorOff
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Label::new(self.config.device_name.clone())
                                            .text_base()
                                            .font_semibold(),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .px_2()
                                            .py_0p5()
                                            .rounded_full()
                                            .bg(p.bg)
                                            .border_1()
                                            .border_color(p.border)
                                            .child(
                                                div()
                                                    .w(px(7.0))
                                                    .h(px(7.0))
                                                    .rounded_full()
                                                    .bg(dot_color),
                                            )
                                            .child(
                                                Label::new(status_label)
                                                    .text_xs()
                                                    .text_color(p.muted_fg),
                                            ),
                                    )
                                    .children((active_sessions > 0).then(|| {
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded_full()
                                            .bg(p.primary)
                                            .text_color(p.primary_fg)
                                            .child(
                                                Label::new(tr.active_sessions_count(active_sessions))
                                                    .text_xs(),
                                            )
                                    })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Label::new(format!("{}: {}", tr.lan_address_label(), lan_addr))
                                            .text_xs()
                                            .text_color(p.muted_fg),
                                    )
                                    .child(
                                        Button::new("btn-copy-lan")
                                            .ghost()
                                            .xsmall()
                                            .compact()
                                            .icon(if self.copied_lan_hint {
                                                IconName::Check
                                            } else {
                                                IconName::Copy
                                            })
                                            .label(if self.copied_lan_hint {
                                                tr.copied()
                                            } else {
                                                tr.copy()
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.copy_lan_address(cx);
                                            })),
                                    )
                                    .children(if has_pin {
                                        vec![
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_sm()
                                                .bg(p.bg)
                                                .border_1()
                                                .border_color(p.border)
                                                .child(
                                                    Label::new(tr.pick("已设 PIN", "PIN Set"))
                                                        .text_xs()
                                                        .text_color(p.muted_fg),
                                                )
                                                .into_any_element(),
                                        ]
                                    } else if is_running {
                                        vec![
                                            Button::new("btn-set-lan-pin")
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::Lock)
                                                .label(tr.pick(
                                                    "未设局域网 PIN · 点此设置",
                                                    "No LAN PIN · Set Now",
                                                ))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.show_settings = true;
                                                    cx.notify();
                                                }))
                                                .into_any_element(),
                                        ]
                                    } else {
                                        Vec::new()
                                    })
                                    .children(
                                        (supports_windows_service_controls() && !self.service_managed)
                                            .then(|| {
                                                Button::new("btn-open-svc-settings")
                                                    .ghost()
                                                    .xsmall()
                                                    .icon(IconName::Shield)
                                                    .label(tr.pick("启用锁屏/UAC 服务", "Enable Lock/UAC Service"))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.show_settings = true;
                                                        cx.notify();
                                                    }))
                                            }),
                                    ),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        Switch::new("host-toggle")
                            .checked(is_running)
                            .disabled(self.service_managed)
                            .label(tr.allow_remote_control())
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.toggle_host(*checked, cx);
                            })),
                    ),
            )
    }

    fn render_dashboard(&self, p: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let tr = self.tr();
        let signed_in = self.is_signed_in();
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
        let filtered_lan: Vec<DiscoveredLanPeer> = self
            .lan_peers
            .iter()
            .filter(|peer| {
                search_lower.is_empty()
                    || peer.name.to_ascii_lowercase().contains(&search_lower)
                    || peer.ip.to_ascii_lowercase().contains(&search_lower)
                    || peer.os.to_ascii_lowercase().contains(&search_lower)
            })
            .cloned()
            .collect();

        div()
            .id("dashboard-scroll")
            .flex()
            .flex_col()
            .flex_1()
            .size_full()
            .overflow_y_scroll()
            .items_center()
            .p_5()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .max_w(px(940.0))
                    .gap_5()
                    .child(self.render_this_pc_card(p, cx))
                    .child(
                        // Search + Action Toolbar
                        div()
                            .flex()
                            .flex_col()
                            .gap_2p5()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div().flex_1().child(
                                            Input::new(&self.search_input)
                                                .prefix(
                                                    Icon::new(IconName::Search)
                                                        .small()
                                                        .text_color(p.muted_fg),
                                                )
                                                .cleanable(true),
                                        ),
                                    )
                                    .children(signed_in.then(|| {
                                        Button::new("btn-refresh-relay")
                                            .outline()
                                            .loading(self.refreshing_devices)
                                            .icon(IconName::RefreshCw)
                                            .label(tr.refresh())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.refresh_relay_devices(cx);
                                            }))
                                    }))
                                    .child(
                                        Button::new("btn-scan-lan")
                                            .outline()
                                            .loading(self.scanning_lan)
                                            .icon(IconName::Radar)
                                            .label(tr.scan_lan())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.scan_lan(cx);
                                            })),
                                    )
                                    .child(
                                        {
                                            let btn = Button::new("btn-toggle-direct")
                                                .icon(IconName::Network)
                                                .label(tr.direct_connect_btn());
                                            if self.show_direct_bar {
                                                btn.primary()
                                            } else {
                                                btn.outline()
                                            }
                                        }
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.show_direct_bar = !this.show_direct_bar;
                                            cx.notify();
                                        })),
                                    ),
                            )
                            .children(self.show_direct_bar.then(|| {
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .p_3()
                                    .rounded_lg()
                                    .bg(p.secondary)
                                    .border_1()
                                    .border_color(p.border)
                                    .child(div().flex_1().child(Input::new(&self.manual_ip_input)))
                                    .child(div().w(px(170.0)).child(Input::new(&self.manual_pin_input)))
                                    .child(
                                        Button::new("btn-connect-manual")
                                            .primary()
                                            .icon(IconName::Plug)
                                            .label(tr.connect_now())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.connect_manual_direct(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("btn-close-direct")
                                            .ghost()
                                            .small()
                                            .compact()
                                            .icon(IconName::X)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.show_direct_bar = false;
                                                this.lan_connect_hint = None;
                                                cx.notify();
                                            })),
                                    )
                            }))
                            .children(self.lan_connect_hint.clone().map(|(is_warn, msg)| {
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .px_3()
                                    .py_2()
                                    .rounded_lg()
                                    .bg(p.secondary)
                                    .border_1()
                                    .border_color(if is_warn { p.warning } else { p.primary })
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .flex_1()
                                            .child(
                                                Icon::new(if is_warn {
                                                    IconName::CircleAlert
                                                } else {
                                                    IconName::Lock
                                                })
                                                .small()
                                                .text_color(if is_warn {
                                                    p.warning
                                                } else {
                                                    p.primary
                                                }),
                                            )
                                            .child(Label::new(msg).text_xs()),
                                    )
                                    .child(
                                        Button::new("btn-dismiss-lan-hint")
                                            .ghost()
                                            .xsmall()
                                            .compact()
                                            .icon(IconName::X)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.lan_connect_hint = None;
                                                cx.notify();
                                            })),
                                    )
                            })),
                    )
                    // Section 1: Favorites & Recent
                    .children((!filtered_saved.is_empty()).then(|| {
                        let count = filtered_saved.len();
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(Icon::new(IconName::StarFill).small().text_color(p.warning))
                                    .child(
                                        Label::new(tr.section_recent_favorites())
                                            .text_sm()
                                            .font_semibold(),
                                    )
                                    .child(
                                        Label::new(format!("{count}"))
                                            .text_xs()
                                            .text_color(p.muted_fg),
                                    ),
                            )
                            .children(filtered_saved.into_iter().enumerate().map(|(idx, dev)| {
                                let key_fav = dev.key.clone();
                                let key_del = dev.key.clone();
                                let is_open =
                                    self.sessions.iter().any(|t| t.target_key == dev.key);
                                let title = dev.display_name().to_string();
                                let is_fav = dev.favorite;
                                let icon_name = os_icon(&dev.os);
                                let os_label = tr.format_os(&dev.os);
                                let (is_online, mode_badge, subtitle) = match &dev.kind {
                                    SavedDeviceKind::Relay { device_id } => {
                                        let online = self
                                            .relay_devices
                                            .iter()
                                            .any(|r| r.device_id == *device_id);
                                        let status = if online {
                                            tr.badge_online()
                                        } else {
                                            tr.badge_offline()
                                        };
                                        (online, tr.badge_relay(), format!("{os_label} · {status}"))
                                    }
                                    SavedDeviceKind::DirectLan { ip, port, .. } => {
                                        (true, tr.badge_lan(), format!("{os_label} · {ip}:{port}"))
                                    }
                                };
                                let dev_conn = dev.clone();

                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .px_3p5()
                                    .py_2p5()
                                    .rounded_lg()
                                    .bg(p.bg)
                                    .border_1()
                                    .border_color(p.border)
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_2p5()
                                            .child(
                                                Button::new(("saved-fav", idx))
                                                    .ghost()
                                                    .small()
                                                    .compact()
                                                    .icon(if is_fav {
                                                        Icon::new(IconName::StarFill)
                                                            .text_color(p.warning)
                                                    } else {
                                                        Icon::new(IconName::Star)
                                                            .text_color(p.muted_fg)
                                                    })
                                                    .tooltip(tr.favorite_tip(is_fav))
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.toggle_saved_favorite(&key_fav, cx);
                                                        },
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .w(px(34.0))
                                                    .h(px(34.0))
                                                    .rounded_md()
                                                    .bg(p.secondary)
                                                    .text_color(if is_online {
                                                        p.fg
                                                    } else {
                                                        p.muted_fg
                                                    })
                                                    .child(Icon::new(icon_name).small()),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .gap_0p5()
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_row()
                                                            .items_center()
                                                            .gap_2()
                                                            .child(
                                                                div()
                                                                    .w(px(7.0))
                                                                    .h(px(7.0))
                                                                    .rounded_full()
                                                                    .bg(if is_online {
                                                                        p.success
                                                                    } else {
                                                                        p.muted_fg
                                                                    }),
                                                            )
                                                            .child(
                                                                Label::new(title)
                                                                    .text_sm()
                                                                    .font_semibold(),
                                                            )
                                                            .child(
                                                                div()
                                                                    .px_1p5()
                                                                    .py_0p5()
                                                                    .rounded_sm()
                                                                    .bg(p.secondary)
                                                                    .child(
                                                                        Label::new(mode_badge)
                                                                            .text_xs()
                                                                            .text_color(p.muted_fg),
                                                                    ),
                                                            ),
                                                    )
                                                    .child(
                                                        Label::new(subtitle)
                                                            .text_xs()
                                                            .text_color(p.muted_fg),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap_1p5()
                                            .child(
                                                Button::new(("saved-conn", idx))
                                                    .primary()
                                                    .small()
                                                    .label(if is_open {
                                                        tr.switch_to_tab()
                                                    } else {
                                                        tr.connect()
                                                    })
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.connect_saved_device(
                                                                dev_conn.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .child(
                                                Button::new(("saved-del", idx))
                                                    .ghost()
                                                    .small()
                                                    .compact()
                                                    .icon(IconName::X)
                                                    .tooltip(tr.remove_history_tip())
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.remove_saved_device(&key_del, cx);
                                                        },
                                                    )),
                                            ),
                                    )
                            }))
                    }))
                    // Section 2: My Online Relay Devices (when signed in)
                    .children(signed_in.then(|| {
                        let count = filtered_relay.len();
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(Icon::new(IconName::Globe).small().text_color(p.primary))
                                    .child(
                                        Label::new(tr.section_my_devices())
                                            .text_sm()
                                            .font_semibold(),
                                    )
                                    .child(
                                        Label::new(format!("{count}"))
                                            .text_xs()
                                            .text_color(p.muted_fg),
                                    ),
                            )
                            .children(if filtered_relay.is_empty() {
                                vec![
                                    div()
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .justify_center()
                                        .gap_2()
                                        .py_6()
                                        .px_4()
                                        .rounded_xl()
                                        .bg(p.secondary)
                                        .border_1()
                                        .border_color(p.border)
                                        .child(
                                            Icon::new(IconName::Monitor)
                                                .large()
                                                .text_color(p.muted_fg),
                                        )
                                        .child(
                                            Label::new(if search_query.is_empty() {
                                                tr.empty_devices_title()
                                            } else {
                                                tr.no_search_matches()
                                            })
                                            .text_sm()
                                            .font_medium(),
                                        )
                                        .children(search_query.is_empty().then(|| {
                                            Label::new(tr.empty_devices_hint())
                                                .text_xs()
                                                .text_color(p.muted_fg)
                                        }))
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
                                        let subtitle = tr
                                            .format_device_lan_summary(&dev.os, &dev.lan_addrs);
                                        let icon_name = os_icon(&dev.os);

                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .px_3p5()
                                            .py_3()
                                            .rounded_lg()
                                            .bg(p.bg)
                                            .border_1()
                                            .border_color(p.border)
                                            .gap_3()
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_3()
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .w(px(36.0))
                                                            .h(px(36.0))
                                                            .rounded_md()
                                                            .bg(p.secondary)
                                                            .child(Icon::new(icon_name).small()),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_col()
                                                            .gap_0p5()
                                                            .child(
                                                                div()
                                                                    .flex()
                                                                    .flex_row()
                                                                    .items_center()
                                                                    .gap_2()
                                                                    .child(
                                                                        div()
                                                                            .w(px(7.0))
                                                                            .h(px(7.0))
                                                                            .rounded_full()
                                                                            .bg(p.success),
                                                                    )
                                                                    .child(
                                                                        Label::new(dev.name.clone())
                                                                            .text_sm()
                                                                            .font_semibold(),
                                                                    )
                                                                    .children(is_self.then(|| {
                                                                        div()
                                                                            .px_1p5()
                                                                            .py_0p5()
                                                                            .rounded_sm()
                                                                            .bg(p.secondary)
                                                                            .child(
                                                                                Label::new(
                                                                                    tr.this_pc_badge(),
                                                                                )
                                                                                .text_xs()
                                                                                .text_color(
                                                                                    p.muted_fg,
                                                                                ),
                                                                            )
                                                                    })),
                                                            )
                                                            .child(
                                                                Label::new(subtitle)
                                                                    .text_xs()
                                                                    .text_color(p.muted_fg),
                                                            ),
                                                    ),
                                            )
                                            .child(
                                                {
                                                    let btn = Button::new(("connect-relay", idx))
                                                        .small()
                                                        .disabled(is_self)
                                                        .label(if is_self {
                                                            tr.this_pc_badge()
                                                        } else if is_open {
                                                            tr.switch_to_tab()
                                                        } else {
                                                            tr.connect()
                                                        });
                                                    if is_self { btn.outline() } else { btn.primary() }
                                                }
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.connect_relay_device(
                                                            dev_id.clone(),
                                                            window,
                                                            cx,
                                                        );
                                                    },
                                                )),
                                            )
                                            .into_any_element()
                                    })
                                    .collect()
                            })
                    }))
                    // Section 3: Discovered LAN peers (always shown in LAN-only mode, or whenever peers exist)
                    .children((!filtered_lan.is_empty() || !signed_in).then(|| {
                        let count = filtered_lan.len();
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(Icon::new(IconName::Wifi).small().text_color(p.success))
                                    .child(
                                        Label::new(tr.section_lan_devices())
                                            .text_sm()
                                            .font_semibold(),
                                    )
                                    .child(
                                        Label::new(format!("{count}"))
                                            .text_xs()
                                            .text_color(p.muted_fg),
                                    ),
                            )
                            .children(if filtered_lan.is_empty() {
                                vec![
                                    div()
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .gap_2()
                                        .py_6()
                                        .px_4()
                                        .rounded_xl()
                                        .bg(p.secondary)
                                        .border_1()
                                        .border_color(p.border)
                                        .child(
                                            Icon::new(IconName::Wifi)
                                                .large()
                                                .text_color(p.muted_fg),
                                        )
                                        .child(
                                            Label::new(tr.empty_lan_hint())
                                                .text_xs()
                                                .text_color(p.muted_fg),
                                        )
                                        .into_any_element(),
                                ]
                            } else {
                                filtered_lan
                                    .iter()
                                    .enumerate()
                                    .map(|(idx, peer)| {
                                        let ip = peer.ip.clone();
                                        let port = peer.direct_port;
                                        let os_str = tr.format_os(&peer.os);
                                        let info = format!("{os_str} · {ip}:{port}");
                                        let peer_conn = peer.clone();
                                        let target_key = format!("lan:{ip}:{port}");
                                        let has_saved_pin = self
                                            .config
                                            .saved_devices
                                            .iter()
                                            .any(|d| {
                                                d.key == target_key
                                                    && matches!(
                                                        &d.kind,
                                                        SavedDeviceKind::DirectLan { pin, .. }
                                                            if !pin.trim().is_empty()
                                                    )
                                            });
                                        let pin_badge = if !peer.pin_configured {
                                            Some((tr.pick("未设 PIN", "No PIN"), p.warning))
                                        } else if has_saved_pin {
                                            Some((tr.pick("已保存 PIN", "PIN Saved"), p.success))
                                        } else {
                                            Some((tr.pick("需 PIN", "PIN"), p.muted_fg))
                                        };
                                        let icon_name = os_icon(&peer.os);
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .px_3p5()
                                            .py_3()
                                            .rounded_lg()
                                            .bg(p.bg)
                                            .border_1()
                                            .border_color(p.border)
                                            .gap_3()
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap_3()
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .w(px(36.0))
                                                            .h(px(36.0))
                                                            .rounded_md()
                                                            .bg(p.secondary)
                                                            .child(Icon::new(icon_name).small()),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_col()
                                                            .gap_0p5()
                                                            .child(
                                                                div()
                                                                    .flex()
                                                                    .flex_row()
                                                                    .items_center()
                                                                    .gap_2()
                                                                    .child(
                                                                        Label::new(
                                                                            peer.name.clone(),
                                                                        )
                                                                        .text_sm()
                                                                        .font_semibold(),
                                                                    )
                                                                    .children(pin_badge.map(
                                                                        |(badge_txt, color)| {
                                                                            div()
                                                                                .px_1p5()
                                                                                .py_0p5()
                                                                                .rounded_sm()
                                                                                .bg(p.secondary)
                                                                                .child(
                                                                                    Label::new(
                                                                                        badge_txt,
                                                                                    )
                                                                                    .text_xs()
                                                                                    .text_color(
                                                                                        color,
                                                                                    ),
                                                                                )
                                                                        },
                                                                    )),
                                                            )
                                                            .child(
                                                                Label::new(info)
                                                                    .text_xs()
                                                                    .text_color(p.muted_fg),
                                                            ),
                                                    ),
                                            )
                                            .child(
                                                Button::new(("connect-lan", idx))
                                                    .primary()
                                                    .small()
                                                    .label(tr.connect())
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.connect_discovered_lan_peer(
                                                                peer_conn.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                            .into_any_element()
                                    })
                                    .collect()
                            })
                    })),
            )
    }

    fn render_settings_drawer(&self, p: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let tr = self.tr();
        let signed_in = self.is_signed_in();
        let account_summary = if signed_in {
            tr.signed_in_as(&self.config.username, &self.config.server_host)
        } else {
            tr.not_signed_in().to_string()
        };

        div()
            .absolute()
            .inset_0()
            .flex()
            .flex_row()
            .child(
                // Semi-transparent click-to-dismiss backdrop
                div()
                    .id("settings-backdrop")
                    .flex_1()
                    .h_full()
                    .bg(rgba(0x00000055))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_settings = false;
                        cx.notify();
                    })),
            )
            .child(
                // Right slide-over drawer with independent vertical scroll (never clips on 720p/150% DPI)
                div()
                    .flex()
                    .flex_col()
                    .w(px(400.0))
                    .h_full()
                    .bg(p.bg)
                    .border_l_1()
                    .border_color(p.border)
                    .shadow_lg()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px_4()
                            .py_3()
                            .border_b_1()
                            .border_color(p.border)
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_2()
                                    .child(Icon::new(IconName::Settings).small())
                                    .child(Label::new(tr.settings_title()).font_semibold()),
                            )
                            .child(
                                Button::new("btn-close-settings")
                                    .ghost()
                                    .small()
                                    .compact()
                                    .icon(IconName::X)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_settings = false;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .id("settings-drawer-scroll")
                            .flex()
                            .flex_col()
                            .flex_1()
                            .overflow_y_scroll()
                            .p_4()
                            .gap_4()
                            // Group 1: This Device & Access
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2p5()
                                    .p_3p5()
                                    .rounded_lg()
                                    .bg(p.secondary)
                                    .border_1()
                                    .border_color(p.border)
                                    .child(Label::new(tr.group_device()).text_sm().font_semibold())
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(
                                                Label::new(tr.device_name_label())
                                                    .text_xs()
                                                    .text_color(p.muted_fg),
                                            )
                                            .child(Input::new(&self.device_name_input)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(
                                                Label::new(tr.lan_pin_label())
                                                    .text_xs()
                                                    .text_color(p.muted_fg),
                                            )
                                            .child(Input::new(&self.direct_pin_input)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .pt_1()
                                            .border_t_1()
                                            .border_color(p.border)
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_row()
                                                            .items_center()
                                                            .gap_1p5()
                                                            .child(
                                                                Icon::new(IconName::EyeOff)
                                                                    .xsmall()
                                                                    .text_color(p.muted_fg),
                                                            )
                                                            .child(
                                                                Label::new(
                                                                    tr.privacy_blackout_label(),
                                                                )
                                                                .text_xs(),
                                                            ),
                                                    )
                                                    .child(
                                                        Switch::new("sw-privacy-blackout")
                                                            .checked(self.config.privacy_blackout)
                                                            .on_click(cx.listener(
                                                                |this, checked: &bool, _, cx| {
                                                                    this.toggle_privacy_blackout(
                                                                        *checked, cx,
                                                                    );
                                                                },
                                                            )),
                                                    ),
                                            )
                                            .child(
                                                Label::new(tr.privacy_blackout_desc())
                                                    .text_xs()
                                                    .text_color(p.muted_fg),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .justify_end()
                                            .pt_1()
                                            .child(
                                                Button::new("btn-save-device")
                                                    .primary()
                                                    .small()
                                                    .icon(IconName::Check)
                                                    .label(tr.save_settings())
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.save_settings_explicit(cx);
                                                    })),
                                            ),
                                    ),
                            )
                            // Group 2: Relay Server & Account
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2p5()
                                    .p_3p5()
                                    .rounded_lg()
                                    .bg(p.secondary)
                                    .border_1()
                                    .border_color(p.border)
                                    .child(Label::new(tr.group_server()).text_sm().font_semibold())
                                    .child(
                                        Label::new(account_summary)
                                            .text_xs()
                                            .text_color(p.muted_fg),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(
                                                Label::new(tr.server_address())
                                                    .text_xs()
                                                    .text_color(p.muted_fg),
                                            )
                                            .child(Input::new(&self.server_input)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap_1()
                                            .child(
                                                Label::new(tr.http_proxy())
                                                    .text_xs()
                                                    .text_color(p.muted_fg),
                                            )
                                            .child(Input::new(&self.proxy_input)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .pt_1()
                                            .gap_2()
                                            .child(
                                                Button::new("btn-save-net")
                                                    .outline()
                                                    .small()
                                                    .label(tr.save_settings())
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.save_settings_explicit(cx);
                                                    })),
                                            )
                                            .child(if signed_in {
                                                Button::new("btn-settings-signout")
                                                    .danger()
                                                    .small()
                                                    .icon(IconName::LogOut)
                                                    .label(tr.sign_out())
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.sign_out(window, cx);
                                                    }))
                                            } else {
                                                Button::new("btn-settings-signin")
                                                    .primary()
                                                    .small()
                                                    .icon(IconName::LogIn)
                                                    .label(tr.back_to_sign_in())
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.lan_only_mode = false;
                                                        this.show_settings = false;
                                                        cx.notify();
                                                    }))
                                            }),
                                    ),
                            )
                            // Group 3: Video & System
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_3()
                                    .p_3p5()
                                    .rounded_lg()
                                    .bg(p.secondary)
                                    .border_1()
                                    .border_color(p.border)
                                    .child(
                                        Label::new(tr.group_video_system())
                                            .text_sm()
                                            .font_semibold(),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(Label::new(tr.codec_label()).text_xs())
                                            .child(
                                                Button::new("btn-codec")
                                                    .outline()
                                                    .small()
                                                    .icon(IconName::Cpu)
                                                    .label(
                                                        tr.codec_label_value(
                                                            self.config.codec_preference,
                                                        ),
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.cycle_codec_preference(cx);
                                                    })),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .child(Label::new(tr.appearance_dark()).text_xs())
                                            .child(
                                                Switch::new("sw-dark-mode")
                                                    .checked(self.config.dark_mode)
                                                    .on_click(cx.listener(
                                                        |this, _, window, cx| {
                                                            this.toggle_theme(window, cx);
                                                        },
                                                    )),
                                            ),
                                    )
                                    .children(self.tray_active.then(|| {
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .child(Label::new(tr.close_to_tray()).text_xs())
                                            .child(
                                                Switch::new("sw-tray-close")
                                                    .checked(self.config.minimize_to_tray)
                                                    .on_click(cx.listener(
                                                        |this, checked: &bool, _, cx| {
                                                            this.toggle_minimize_to_tray(
                                                                *checked, cx,
                                                            );
                                                        },
                                                    )),
                                            )
                                    })),
                            )
                            // Group 4: Windows Background Service (Windows only)
                            .children(supports_windows_service_controls().then(|| {
                                let installed = self.service_managed;
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2p5()
                                    .p_3p5()
                                    .rounded_lg()
                                    .bg(p.secondary)
                                    .border_1()
                                    .border_color(p.border)
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                Label::new(tr.group_windows_service())
                                                    .text_sm()
                                                    .font_semibold(),
                                            )
                                            .child(
                                                div()
                                                    .px_2()
                                                    .py_0p5()
                                                    .rounded_full()
                                                    .bg(if installed { p.success } else { p.muted })
                                                    .child(
                                                        Label::new(if installed {
                                                            tr.pick("运行中", "Running")
                                                        } else {
                                                            tr.pick("未运行", "Stopped")
                                                        })
                                                        .text_xs()
                                                        .text_color(if installed {
                                                            p.primary_fg
                                                        } else {
                                                            p.muted_fg
                                                        }),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        Label::new(tr.windows_service_desc())
                                            .text_xs()
                                            .text_color(p.muted_fg),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .gap_2()
                                            .child(
                                                {
                                                    let btn = Button::new("btn-win-svc")
                                                        .small()
                                                        .icon(IconName::ShieldCheck)
                                                        .label(if installed {
                                                            tr.uninstall_service()
                                                        } else {
                                                            tr.install_service()
                                                        });
                                                    if installed {
                                                        btn.danger()
                                                    } else {
                                                        btn.primary()
                                                    }
                                                }
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.trigger_windows_service_action(
                                                        !installed, cx,
                                                    );
                                                })),
                                            )
                                            .child(
                                                Button::new("btn-win-svc-check")
                                                    .outline()
                                                    .small()
                                                    .icon(IconName::RefreshCw)
                                                    .label(tr.check_status())
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.refresh_service_status(cx);
                                                    })),
                                            ),
                                    )
                            }))
                            // Group 5: Windows Virtual Display Driver (Windows only)
                            .children(supports_windows_service_controls().then(|| {
                                let vdd_installed = is_windows_vdd_installed();
                                let vdd_count = if vdd_installed {
                                    active_windows_vdd_count()
                                } else {
                                    0
                                };
                                let badge_text = if vdd_installed {
                                    if tr.is_zh() {
                                        format!("已安装 · {vdd_count} 屏")
                                    } else {
                                        format!("Installed · {vdd_count}")
                                    }
                                } else {
                                    tr.pick("未安装", "Not Installed").to_string()
                                };
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2p5()
                                    .p_3p5()
                                    .rounded_lg()
                                    .bg(p.secondary)
                                    .border_1()
                                    .border_color(p.border)
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                Label::new(tr.group_windows_vdd())
                                                    .text_sm()
                                                    .font_semibold(),
                                            )
                                            .child(
                                                div()
                                                    .px_2()
                                                    .py_0p5()
                                                    .rounded_full()
                                                    .bg(if vdd_installed {
                                                        p.success
                                                    } else {
                                                        p.muted
                                                    })
                                                    .child(
                                                        Label::new(badge_text)
                                                            .text_xs()
                                                            .text_color(if vdd_installed {
                                                                p.primary_fg
                                                            } else {
                                                                p.muted_fg
                                                            }),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        Label::new(tr.windows_vdd_desc())
                                            .text_xs()
                                            .text_color(p.muted_fg),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .child(Label::new(tr.auto_vdd_label()).text_xs())
                                            .child(
                                                Switch::new("sw-auto-vdd")
                                                    .checked(self.config.virtual_display)
                                                    .on_click(cx.listener(
                                                        |this, checked: &bool, _, cx| {
                                                            this.toggle_virtual_display(
                                                                *checked, cx,
                                                            );
                                                        },
                                                    )),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .flex_wrap()
                                            .gap_1p5()
                                            .child(
                                                {
                                                    let btn = Button::new("btn-win-vdd-drv")
                                                        .xsmall()
                                                        .icon(IconName::Monitor)
                                                        .label(if vdd_installed {
                                                            tr.pick("卸载驱动", "Uninstall Driver")
                                                        } else {
                                                            tr.pick(
                                                                "安装驱动 (管理员)",
                                                                "Install Driver (UAC)",
                                                            )
                                                        });
                                                    if vdd_installed {
                                                        btn.danger()
                                                    } else {
                                                        btn.primary()
                                                    }
                                                }
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.trigger_windows_vdd_driver(
                                                        !vdd_installed,
                                                        cx,
                                                    );
                                                })),
                                            )
                                            .children(vdd_installed.then(|| {
                                                Button::new("btn-win-vdd-add")
                                                    .outline()
                                                    .xsmall()
                                                    .label(tr.pick("添加虚拟屏", "Add Screen"))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.trigger_windows_vdd_plug(true, cx);
                                                    }))
                                            }))
                                            .children((vdd_installed && vdd_count > 0).then(|| {
                                                Button::new("btn-win-vdd-rm")
                                                    .outline()
                                                    .xsmall()
                                                    .label(tr.pick("移除虚拟屏", "Remove Screen"))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.trigger_windows_vdd_plug(false, cx);
                                                    }))
                                            }))
                                            .child(
                                                Button::new("btn-win-vdd-check")
                                                    .ghost()
                                                    .xsmall()
                                                    .compact()
                                                    .icon(IconName::RefreshCw)
                                                    .tooltip(tr.check_status())
                                                    .on_click(cx.listener(|_, _, _, cx| {
                                                        cx.notify();
                                                    })),
                                            ),
                                    )
                            })),
                    )
                    .child(
                        div()
                            .px_4()
                            .py_2p5()
                            .border_t_1()
                            .border_color(p.border)
                            .child(
                                Label::new(format!(
                                    "RelayDesk v{} · {}",
                                    env!("CARGO_PKG_VERSION"),
                                    self.config_path.display()
                                ))
                                .text_xs()
                                .text_color(p.muted_fg),
                            ),
                    ),
            )
    }
}

impl Render for RelayDeskApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Palette::from_theme(cx.theme());
        let is_fullscreen = window.is_fullscreen();
        let show_tabs = !self.sessions.is_empty() && !is_fullscreen;

        if let ActiveTab::Session(active_id) = self.active_tab {
            if let Some(tab) = self.sessions.iter().find(|t| t.id == active_id) {
                let viewer = tab.viewer.clone();
                return div()
                    .flex()
                    .flex_col()
                    .size_full()
                    .bg(p.bg)
                    .children(show_tabs.then(|| self.render_tab_bar(p, cx)))
                    .child(div().flex_1().size_full().overflow_hidden().child(viewer))
                    .into_any_element();
            }
        }

        let show_login = !self.is_signed_in() && !self.lan_only_mode;

        div()
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .bg(p.bg)
            .text_color(p.fg)
            .children(show_tabs.then(|| self.render_tab_bar(p, cx)))
            .child(self.render_top_header(p, cx))
            .child(if show_login {
                self.render_login_view(p, cx).into_any_element()
            } else {
                self.render_dashboard(p, cx).into_any_element()
            })
            .child(
                // Compact subtle status footer
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .px_5()
                    .py_1p5()
                    .bg(p.bg)
                    .border_t_1()
                    .border_color(p.border)
                    .child(
                        Label::new(self.status_message.clone())
                            .text_xs()
                            .text_color(p.muted_fg),
                    )
                    .child(
                        Label::new(format!("v{}", env!("CARGO_PKG_VERSION")))
                            .text_xs()
                            .text_color(p.muted_fg),
                    ),
            )
            .children(self.show_settings.then(|| self.render_settings_drawer(p, cx)))
            .into_any_element()
    }
}
