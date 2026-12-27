#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

mod key_grab;

use anyhow::Result;
use clap::Parser;
use key_grab::SystemKeyGrabber;
use relaydesk_core::{
    HostStatus,
    capture::ScreenCapturer,
    codec::BgraFrame,
    config::AppConfig,
    host::{HostBackendFactory, HostEngine, HostRuntime, InProcessHostRuntime},
    input::InputInjector,
    platform::PlatformHostBackendFactory,
    viewer::ViewerHandle,
};
use relaydesk_proto::{MouseButton as ProtoMouseButton, UnifiedKeyCode};
use relaydesk_ui::bridge::{AutoConnectRequest, PlatformBridge, register_platform_bridge};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tracing::info;

#[derive(Debug, Parser)]
#[command(
    name = "relaydesk",
    about = "RelayDesk remote desktop client (NSH GUI, --host-only, & Windows Service)"
)]
struct Cli {
    /// Run headless host agent without GUI.
    #[arg(long)]
    host_only: bool,

    /// Internal flag used by RelayDeskService when launching the SYSTEM console session worker.
    #[arg(long, hide = true)]
    service_worker: bool,

    /// Run as Windows Session-0 Service (`RelayDeskService`, invoked by Windows SCM).
    #[arg(long)]
    service: bool,

    /// Install and start `RelayDeskService` (Windows Administrator required; enables lock-screen unlock & UAC).
    #[arg(long)]
    install_service: bool,

    /// Stop and remove `RelayDeskService` (Windows Administrator required).
    #[arg(long)]
    uninstall_service: bool,

    /// Install the bundled Windows Virtual Display Driver (Amyuni usbmmidd_v2; Administrator required).
    #[arg(long)]
    install_vdd: bool,

    /// Uninstall the Windows Virtual Display Driver (Administrator required).
    #[arg(long)]
    uninstall_vdd: bool,

    /// Stream an animated synthetic 1280x720 test pattern instead of OS screen capture (for headless/WSL2 testing).
    #[arg(long)]
    test_pattern: bool,

    /// Automatically open a direct LAN viewer session on startup (`IP:PORT`).
    #[arg(long)]
    connect_lan: Option<String>,

    /// Automatically connect to a device via the configured relay server (`DEVICE_ID`).
    #[arg(long)]
    connect_relay: Option<String>,

    /// PIN/token used with `--connect-lan`.
    #[arg(long, default_value = "")]
    pin: String,

    /// Optional custom config file path (default: portable `<exe_dir>/config.json` with OS fallback).
    #[arg(long)]
    config: Option<PathBuf>,

    /// Internal flag passed by Windows installers to remove toast notification registration.
    #[arg(long = "nsh-unregister", hide = true)]
    _nsh_unregister: bool,
}

fn effective_startup_config_path(fallback: &Path) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(svc_path) =
            relaydesk_core::platform::windows_service::running_service_config_path()
        {
            return svc_path;
        }
    }
    fallback.to_path_buf()
}

/// In Windows release builds (`windows_subsystem = "windows"`), launching from Explorer
/// never opens a console window. When invoked from an existing terminal with CLI flags
/// (e.g. `--help`, `--install-service`, `--host-only`), attach to the parent console so
/// CLI output remains visible without ever creating a new black console window.
#[cfg(all(not(debug_assertions), target_os = "windows"))]
fn attach_parent_console_if_cli() {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if args.is_empty()
        || args
            .iter()
            .any(|a| a == "--service" || a == "--service-worker")
    {
        return;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
    }
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

/// Opt into Per-Monitor V2 DPI awareness on Windows before creating any windows or
/// invoking GDI/Display APIs.
#[cfg(target_os = "windows")]
fn enable_per_monitor_dpi_awareness() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        SetProcessDpiAwarenessContext,
    };
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_err() {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE);
        }
    }
}

struct HostRuntimeSlot {
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    is_service: bool,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    ipc_direct_port: u16,
    runtime: Box<dyn HostRuntime + Send>,
}

/// Desktop platform bridge plugging native host capture, Windows Service, Windows VDD,
/// and Windows `WH_KEYBOARD_LL` system key grabbing into the shared `relaydesk-ui` crate.
struct DesktopPlatformBridge {
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    rt: Arc<tokio::runtime::Runtime>,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    backend: Arc<dyn HostBackendFactory>,
    wayland_restore_token: Arc<Mutex<Option<String>>>,
    /// Non-service fallback config path (`--config` or `AppConfig::default_path()`).
    config_path: PathBuf,
    auto_connect: Option<AutoConnectRequest>,
    host_runtime: Mutex<HostRuntimeSlot>,
    key_grabber: Mutex<Option<SystemKeyGrabber>>,
}

impl DesktopPlatformBridge {
    fn new(
        rt: Arc<tokio::runtime::Runtime>,
        config_path: PathBuf,
        auto_connect: Option<AutoConnectRequest>,
    ) -> Self {
        let effective_path = effective_startup_config_path(&config_path);
        let save_path = config_path.clone();
        let initial_cfg = AppConfig::load_or_default(&effective_path);
        let wayland_restore_token = Arc::new(Mutex::new(initial_cfg.wayland_restore_token.clone()));
        let token_cb = Arc::clone(&wayland_restore_token);
        let backend: Arc<dyn HostBackendFactory> = Arc::new(PlatformHostBackendFactory::new(
            rt.handle().clone(),
            initial_cfg.wayland_restore_token.clone(),
            Some(Arc::new(move |new_tok| {
                if let Ok(mut g) = token_cb.lock() {
                    *g = Some(new_tok.clone());
                }
                let mut updated = AppConfig::load_or_default(&save_path);
                updated.wayland_restore_token = Some(new_tok);
                let _ = updated.save(&save_path);
            })),
        ));

        #[cfg(target_os = "windows")]
        let (is_service, ipc_direct_port, runtime): (bool, u16, Box<dyn HostRuntime + Send>) =
            if relaydesk_core::platform::windows_service::IpcHostRuntime::is_service_running() {
                (
                    true,
                    initial_cfg.direct_port,
                    Box::new(relaydesk_core::platform::windows_service::IpcHostRuntime::new(
                        initial_cfg.direct_port,
                    )),
                )
            } else {
                (
                    false,
                    initial_cfg.direct_port,
                    Box::new(InProcessHostRuntime::new(
                        rt.handle().clone(),
                        Arc::clone(&backend),
                    )),
                )
            };
        #[cfg(not(target_os = "windows"))]
        let (is_service, ipc_direct_port, runtime): (bool, u16, Box<dyn HostRuntime + Send>) = (
            false,
            initial_cfg.direct_port,
            Box::new(InProcessHostRuntime::new(
                rt.handle().clone(),
                Arc::clone(&backend),
            )),
        );

        Self {
            rt,
            backend,
            wayland_restore_token,
            config_path,
            auto_connect,
            host_runtime: Mutex::new(HostRuntimeSlot {
                is_service,
                ipc_direct_port,
                runtime,
            }),
            key_grabber: Mutex::new(None),
        }
    }

    /// Dynamically switch between `InProcessHostRuntime` and `IpcHostRuntime` when
    /// `RelayDeskService` is installed/started or stopped/uninstalled after launch, and keep
    /// `IpcHostRuntime.direct_port` in sync with the service config.
    fn sync_runtime_mode_locked(
        &self,
        slot: &mut HostRuntimeSlot,
        service_running: bool,
        direct_port: u16,
    ) {
        #[cfg(target_os = "windows")]
        {
            if service_running && (!slot.is_service || slot.ipc_direct_port != direct_port) {
                if !slot.is_service {
                    slot.runtime.stop();
                }
                slot.runtime = Box::new(
                    relaydesk_core::platform::windows_service::IpcHostRuntime::new(direct_port),
                );
                slot.is_service = true;
                slot.ipc_direct_port = direct_port;
            } else if !service_running && slot.is_service {
                slot.runtime = Box::new(InProcessHostRuntime::new(
                    self.rt.handle().clone(),
                    Arc::clone(&self.backend),
                ));
                slot.is_service = false;
                slot.ipc_direct_port = direct_port;
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (slot, service_running, direct_port);
        }
    }
}

impl PlatformBridge for DesktopPlatformBridge {
    fn is_host_capable(&self) -> bool {
        true
    }

    fn initial_config_path(&self) -> PathBuf {
        self.config_path.clone()
    }

    fn initial_auto_connect(&self) -> Option<AutoConnectRequest> {
        self.auto_connect.clone()
    }

    fn start_host(&self, cfg: &AppConfig) -> Result<()> {
        let svc_running = self.is_windows_service_running();
        let mut guard = self
            .host_runtime
            .lock()
            .map_err(|_| anyhow::anyhow!("host runtime mutex poisoned"))?;
        self.sync_runtime_mode_locked(&mut guard, svc_running, cfg.direct_port);
        guard.runtime.start(cfg.to_host_config())
    }

    fn stop_host(&self) {
        if let Ok(mut guard) = self.host_runtime.lock() {
            guard.runtime.stop();
        }
    }

    fn host_status(&self) -> HostStatus {
        self.host_runtime
            .lock()
            .map(|g| g.runtime.status())
            .unwrap_or(HostStatus::Stopped)
    }

    fn latest_wayland_restore_token(&self) -> Option<String> {
        self.wayland_restore_token
            .lock()
            .ok()
            .and_then(|g| g.clone())
    }

    fn poll_host_state(&self) -> (HostStatus, bool, Option<PathBuf>) {
        #[cfg(target_os = "windows")]
        {
            use relaydesk_core::platform::windows_service::query_service_status;
            use relaydesk_core::service_ipc::ServiceResponse;
            // Single IPC snapshot instead of querying status, config path, and host status separately.
            let (svc_running, svc_cfg, worker_pid) = match query_service_status() {
                Some(ServiceResponse::Status {
                    running: true,
                    worker_pid,
                    config_path,
                    ..
                }) => {
                    let trimmed = config_path.trim();
                    let path = if trimmed.is_empty() {
                        AppConfig::shared_service_path()
                    } else {
                        PathBuf::from(trimmed)
                    };
                    (true, Some(path), worker_pid)
                }
                _ => (false, None, None),
            };
            let direct_port = svc_cfg
                .as_deref()
                .map(|p| AppConfig::load_or_default(p).direct_port)
                .unwrap_or(21121);
            let status = if let Ok(mut guard) = self.host_runtime.lock() {
                self.sync_runtime_mode_locked(&mut guard, svc_running, direct_port);
                if svc_running {
                    HostStatus::Running {
                        direct_port,
                        relay_connected: worker_pid.is_some(),
                        active_sessions: 0,
                    }
                } else {
                    guard.runtime.status()
                }
            } else {
                HostStatus::Stopped
            };
            (status, svc_running, svc_cfg)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let status = self.host_status();
            (status, false, None)
        }
    }

    fn supports_key_grab(&self) -> bool {
        key_grab::supports_os_key_grab()
    }

    fn set_key_grab(&self, handle: Option<ViewerHandle>) {
        if let Ok(mut slot) = self.key_grabber.lock() {
            if let Some(mut old) = slot.take() {
                old.set_active(false);
            }
            if let Some(h) = handle {
                let mut grabber = SystemKeyGrabber::new(h);
                grabber.set_active(true);
                *slot = Some(grabber);
            }
        }
    }

    fn supports_windows_service(&self) -> bool {
        cfg!(target_os = "windows")
    }

    fn is_windows_service_running(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            relaydesk_core::platform::windows_service::IpcHostRuntime::is_service_running()
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    fn running_windows_service_config_path(&self) -> Option<PathBuf> {
        #[cfg(target_os = "windows")]
        {
            relaydesk_core::platform::windows_service::running_service_config_path()
        }
        #[cfg(not(target_os = "windows"))]
        {
            None
        }
    }

    fn reload_windows_service(&self) -> Result<()> {
        #[cfg(target_os = "windows")]
        {
            relaydesk_core::platform::windows_service::request_service_reload()?;
            let cfg = AppConfig::load_or_default(&effective_startup_config_path(&self.config_path));
            if let Ok(mut slot) = self.host_runtime.lock()
                && slot.is_service
            {
                slot.ipc_direct_port = cfg.direct_port;
            }
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        {
            Ok(())
        }
    }

    fn launch_windows_service_uac(&self, flag: &str) -> Result<()> {
        #[cfg(target_os = "windows")]
        {
            relaydesk_core::platform::windows_service::launch_elevated_service_command(flag)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = flag;
            anyhow::bail!("Windows Service is only supported on Windows")
        }
    }

    fn supports_windows_vdd(&self) -> bool {
        cfg!(target_os = "windows")
    }

    fn is_windows_vdd_installed(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            relaydesk_core::platform::windows_vdd::is_vdd_driver_installed()
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    fn active_windows_vdd_count(&self) -> usize {
        #[cfg(target_os = "windows")]
        {
            relaydesk_core::platform::windows_vdd::active_virtual_monitor_count()
        }
        #[cfg(not(target_os = "windows"))]
        {
            0
        }
    }

    fn launch_windows_vdd_uac(&self, flag: &str) -> Result<()> {
        #[cfg(target_os = "windows")]
        {
            relaydesk_core::platform::windows_vdd::launch_elevated_vdd_action(flag)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = flag;
            anyhow::bail!("Windows Virtual Display is only supported on Windows")
        }
    }

    fn plug_windows_vdd(&self, plug_in: bool) -> Result<()> {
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
}

fn main() -> Result<()> {
    #[cfg(target_os = "windows")]
    enable_per_monitor_dpi_awareness();

    #[cfg(all(not(debug_assertions), target_os = "windows"))]
    attach_parent_console_if_cli();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "relaydesk=info,relaydesk_core=info,relaydesk_ui=info".into()),
        )
        .init();

    relaydesk_core::init_tls_provider();

    let cli = Cli::parse();

    if cli.install_service
        || cli.uninstall_service
        || cli.service
        || cli.install_vdd
        || cli.uninstall_vdd
    {
        #[cfg(target_os = "windows")]
        {
            if cli.install_service {
                let exe = std::env::current_exe()?;
                relaydesk_core::platform::windows_service::install_service(&exe)?;
                println!(
                    "RelayDeskService installed and started.\nService config: {}",
                    AppConfig::shared_service_path_for_exe(Some(&exe)).display()
                );
                return Ok(());
            }
            if cli.uninstall_service {
                relaydesk_core::platform::windows_service::uninstall_service()?;
                println!("RelayDeskService stopped and removed.");
                return Ok(());
            }
            if cli.install_vdd {
                relaydesk_core::platform::windows_vdd::install_vdd_driver()?;
                println!("Windows virtual display driver installed.");
                return Ok(());
            }
            if cli.uninstall_vdd {
                relaydesk_core::platform::windows_vdd::uninstall_vdd_driver()?;
                println!("Windows virtual display driver uninstalled.");
                return Ok(());
            }
            if cli.service {
                return relaydesk_core::platform::windows_service::run_windows_service();
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            anyhow::bail!(
                "--service, --install-service, --uninstall-service, --install-vdd, and --uninstall-vdd are only supported on Windows"
            );
        }
    }

    let config_path = cli.config.unwrap_or_else(AppConfig::default_path);
    let rt = Arc::new(tokio::runtime::Runtime::new()?);

    if cli.host_only || cli.service_worker {
        return run_host_only(rt, effective_startup_config_path(&config_path), cli.test_pattern);
    }

    let auto_connect = if let Some(raw) = cli.connect_lan {
        let (ip, port) = relaydesk_ui::bridge::parse_host_port(&raw, 21121)
            .map_err(|msg| anyhow::anyhow!("invalid --connect-lan address '{raw}': {msg}"))?;
        Some(AutoConnectRequest::Lan {
            ip,
            port,
            pin: cli.pin.clone(),
        })
    } else {
        cli.connect_relay
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(|device_id| AutoConnectRequest::Relay { device_id })
    };

    let startup_cfg_path = effective_startup_config_path(&config_path);
    let initial_cfg = AppConfig::load_or_default(&startup_cfg_path);
    let initial_dark = initial_cfg.dark_mode;

    let bridge = Arc::new(DesktopPlatformBridge::new(
        Arc::clone(&rt),
        config_path,
        auto_connect,
    ));
    register_platform_bridge(bridge);

    run_desktop_gui(initial_dark)
}

#[cfg(target_os = "windows")]
use nsh_platform_windows as desktop_platform;
#[cfg(all(target_os = "linux", feature = "linux-gui"))]
use nsh_platform_linux as desktop_platform;
#[cfg(target_os = "macos")]
use nsh_platform_macos as desktop_platform;

#[cfg(target_os = "windows")]
fn windows_runtime_icon_path() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let beside_exe = exe_dir.join("icon.ico");
    beside_exe.is_file().then_some(beside_exe)
}

fn run_desktop_gui(initial_dark: bool) -> Result<()> {
    #[cfg(any(
        target_os = "windows",
        target_os = "macos",
        all(target_os = "linux", feature = "linux-gui")
    ))]
    {
        let _ = desktop_platform::run_app(
            desktop_platform::AppSource::Rust(desktop_platform::Root::of::<
                relaydesk_ui::RelayDeskApp,
            >()),
            desktop_platform::AppOptions {
                title: "RelayDesk".to_owned(),
                app_id: "io.relaydesk.app".to_owned(),
                #[cfg(target_os = "windows")]
                icon: windows_runtime_icon_path(),
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                single_instance: true,
                size: (1160, 740),
                appearance: if initial_dark {
                    desktop_platform::Appearance::Dark
                } else {
                    desktop_platform::Appearance::Light
                },
                limits: desktop_platform::Limits::standalone(),
                ..Default::default()
            },
        );
        Ok(())
    }
    #[cfg(not(any(
        target_os = "windows",
        target_os = "macos",
        all(target_os = "linux", feature = "linux-gui")
    )))]
    {
        let _ = initial_dark;
        anyhow::bail!(
            "relaydesk-app was built without a desktop GUI backend. On Linux, run with `--host-only` or rebuild with `--features linux-gui`."
        )
    }
}

fn run_host_only(
    rt: Arc<tokio::runtime::Runtime>,
    config_path: PathBuf,
    test_pattern: bool,
) -> Result<()> {
    let config = AppConfig::load_or_default(&config_path);
    let save_path = config_path.clone();
    let backend: Arc<dyn HostBackendFactory> = if test_pattern {
        info!("starting host-only worker with synthetic 1280x720 test pattern");
        Arc::new(TestPatternBackendFactory)
    } else {
        Arc::new(PlatformHostBackendFactory::new(
            rt.handle().clone(),
            config.wayland_restore_token.clone(),
            Some(Arc::new(move |new_tok| {
                let mut updated = AppConfig::load_or_default(&save_path);
                updated.wayland_restore_token = Some(new_tok);
                let _ = updated.save(&save_path);
            })),
        ))
    };

    let host_cfg = config.to_host_config();

    rt.block_on(async move {
        let engine = HostEngine::start(host_cfg, backend).await?;
        info!(
            direct_port = engine.direct_port(),
            config = %config_path.display(),
            "RelayDesk host-only worker running (press Ctrl+C to stop)"
        );
        tokio::signal::ctrl_c().await?;
        engine.stop();
        Ok(())
    })
}

struct TestPatternBackendFactory;

impl HostBackendFactory for TestPatternBackendFactory {
    fn create_session_io(&self) -> Result<(Box<dyn ScreenCapturer>, Box<dyn InputInjector>)> {
        Ok((
            Box::new(TestPatternCapturer {
                w: 1280,
                h: 720,
                tick: 0,
            }),
            Box::new(LoggingInjector),
        ))
    }
}

struct TestPatternCapturer {
    w: u32,
    h: u32,
    tick: u32,
}

impl ScreenCapturer for TestPatternCapturer {
    fn dimensions(&self) -> (u32, u32) {
        (self.w, self.h)
    }

    fn capture_frame(&mut self) -> Result<Option<BgraFrame>> {
        self.tick = self.tick.wrapping_add(1);
        let stride = (self.w as usize) * 4;
        let mut data = vec![0u8; stride * (self.h as usize)];
        let bar_x = (self.tick * 16) % self.w;
        for y in 0..self.h {
            let row_off = (y as usize) * stride;
            let bg_b = ((y * 255) / self.h) as u8;
            let bg_g = 48u8;
            let bg_r = (255 - bg_b) / 2;
            for x in 0..self.w {
                let i = row_off + (x as usize) * 4;
                if x >= bar_x && x < bar_x + 48 {
                    data[i] = 240;
                    data[i + 1] = 220;
                    data[i + 2] = 60;
                    data[i + 3] = 255;
                } else {
                    data[i] = bg_b;
                    data[i + 1] = bg_g;
                    data[i + 2] = bg_r;
                    data[i + 3] = 255;
                }
            }
        }
        Ok(Some(BgraFrame {
            width: self.w,
            height: self.h,
            stride,
            data,
        }))
    }
}

struct LoggingInjector;

impl InputInjector for LoggingInjector {
    fn mouse_move(&mut self, x_norm: f32, y_norm: f32) -> Result<()> {
        tracing::debug!(x_norm, y_norm, "test-pattern mouse_move");
        Ok(())
    }

    fn mouse_button(&mut self, button: ProtoMouseButton, down: bool) -> Result<()> {
        info!(?button, down, "test-pattern mouse_button");
        Ok(())
    }

    fn mouse_wheel(&mut self, dx: f32, dy: f32) -> Result<()> {
        info!(dx, dy, "test-pattern mouse_wheel");
        Ok(())
    }

    fn key_event(&mut self, code: UnifiedKeyCode, down: bool) -> Result<()> {
        info!(?code, down, "test-pattern key_event");
        Ok(())
    }

    fn text_input(&mut self, text: &str) -> Result<()> {
        info!(%text, "test-pattern text_input");
        Ok(())
    }
}
