#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

#[cfg(target_os = "windows")]
mod d2d_video;
mod key_grab;
mod logging;

use anyhow::Result;
use clap::Parser;
use key_grab::SystemKeyGrabber;
use logging::LogOutput;
use relaydesk_core::{
    HostStatus,
    capture::ScreenCapturer,
    codec::BgraFrame,
    config::AppConfig,
    host::{HostBackendFactory, HostEngine, InProcessHostRuntime},
    input::InputInjector,
    platform::PlatformHostBackendFactory,
    viewer::ViewerHandle,
};
use relaydesk_proto::{MouseButton as ProtoMouseButton, UnifiedKeyCode};
use relaydesk_ui::bridge::{
    AutoConnectRequest, HostPollSnapshot, PlatformBridge, register_platform_bridge,
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tracing::info;

#[derive(Debug, Parser)]
#[command(
    name = "relaydesk-app",
    version,
    about = "RelayDesk remote desktop client (NSH GUI, --host-only, & Windows Service)"
)]
struct Cli {
    /// Run headless host agent without GUI.
    #[arg(long)]
    host_only: bool,

    /// Internal flag used by RelayDeskService when launching the SYSTEM console session worker.
    #[arg(long, hide = true)]
    service_worker: bool,

    /// Internal Win32 named event signaled by RelayDeskService for graceful worker shutdown.
    #[arg(long, hide = true)]
    stop_event: Option<String>,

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

    /// Log level (`off`, `error`, `warn`, `info`, `debug`, `trace`) or `RUST_LOG` filter expression (overrides `RUST_LOG`).
    #[arg(long, value_name = "LEVEL")]
    log_level: Option<String>,

    /// Log output destination (`file` = daily rotating logs kept for 7 days, `console`, or `both`).
    #[arg(long, value_enum, default_value_t = LogOutput::File)]
    log_output: LogOutput,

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
/// (e.g. `--help`, `--install-service`, `--host-only`), attach to the parent console while
/// preserving any redirected file/pipe stdio handles.
#[cfg(all(not(debug_assertions), target_os = "windows"))]
fn attach_parent_console_if_cli() {
    use std::ffi::c_void;
    use std::io::Write;

    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if args.is_empty()
        || args
            .iter()
            .any(|a| a == "--service" || a == "--service-worker")
    {
        return;
    }

    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6; // -10i32 as u32
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5; // -11i32 as u32
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4; // -12i32 as u32
    const FILE_TYPE_DISK: u32 = 1;
    const FILE_TYPE_PIPE: u32 = 3;
    const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
        fn SetConsoleCtrlHandler(
            handler_routine: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
        fn GetStdHandle(n_std_handle: u32) -> *mut c_void;
        fn SetStdHandle(n_std_handle: u32, h_handle: *mut c_void) -> i32;
        fn GetFileType(h_file: *mut c_void) -> u32;
    }

    let is_redirected = |h: *mut c_void| -> bool {
        !h.is_null()
            && h != INVALID_HANDLE_VALUE
            && matches!(unsafe { GetFileType(h) }, FILE_TYPE_DISK | FILE_TYPE_PIPE)
    };

    // `AttachConsole` resets standard handles to `CONIN$`/`CONOUT$`, which would clobber file or
    // pipe redirection inherited from the shell or `relaydesk-app.com`. Save & restore them.
    let saved = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|id| {
        let h = unsafe { GetStdHandle(id) };
        (id, h, is_redirected(h))
    });
    let out_redirected = saved[1].2;

    let attached = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) != 0 };
    if attached {
        // Clear any inherited `IGNORE_CTRL_C` attribute so direct CTRL_C_EVENT delivery works
        // reliably even when `relaydesk-app.exe` is invoked directly without `relaydesk-app.com`.
        unsafe {
            let _ = SetConsoleCtrlHandler(None, 0);
        }
    }

    for (id, h, redirected) in saved {
        if redirected {
            unsafe {
                let _ = SetStdHandle(id, h);
            }
        }
    }

    // When invoked directly as `relaydesk-app.exe` (bypassing `relaydesk-app.com`), Windows' GUI
    // subsystem lets PowerShell/CMD reprint its prompt before we attach; emit a leading newline so
    // CLI output starts on a fresh line instead of gluing onto the prompt text.
    if attached && !out_redirected && std::env::var_os("RELAYDESK_CLI_SHIM").is_none() {
        let _ = std::io::stdout().write_all(b"\n");
    }
}

enum ActiveHost {
    InProcess(Box<InProcessHostRuntime>),
    #[cfg(target_os = "windows")]
    WindowsService { direct_port: u16 },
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
    host: Mutex<ActiveHost>,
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
        let host = if relaydesk_core::platform::windows_service::is_service_running() {
            ActiveHost::WindowsService {
                direct_port: initial_cfg.direct_port,
            }
        } else {
            ActiveHost::InProcess(Box::new(InProcessHostRuntime::new(
                rt.handle().clone(),
                Arc::clone(&backend),
            )))
        };
        #[cfg(not(target_os = "windows"))]
        let host = ActiveHost::InProcess(Box::new(InProcessHostRuntime::new(
            rt.handle().clone(),
            Arc::clone(&backend),
        )));

        Self {
            rt,
            backend,
            wayland_restore_token,
            config_path,
            auto_connect,
            host: Mutex::new(host),
            key_grabber: Mutex::new(None),
        }
    }

    /// Dynamically switch between in-process and Windows Service host mode when
    /// `RelayDeskService` starts or stops after launch, keeping `direct_port` in sync.
    #[cfg(target_os = "windows")]
    fn sync_host_mode_locked(
        &self,
        host: &mut ActiveHost,
        service_running: bool,
        direct_port: u16,
    ) {
        match (service_running, host) {
            (true, ActiveHost::WindowsService { direct_port: port }) => {
                *port = direct_port;
            }
            (true, slot @ ActiveHost::InProcess(_)) => {
                if let ActiveHost::InProcess(rt) = slot {
                    rt.stop();
                }
                *slot = ActiveHost::WindowsService { direct_port };
            }
            (false, slot @ ActiveHost::WindowsService { .. }) => {
                *slot = ActiveHost::InProcess(Box::new(InProcessHostRuntime::new(
                    self.rt.handle().clone(),
                    Arc::clone(&self.backend),
                )));
            }
            (false, ActiveHost::InProcess(_)) => {}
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
        let mut guard = self
            .host
            .lock()
            .map_err(|_| anyhow::anyhow!("host runtime mutex poisoned"))?;
        #[cfg(target_os = "windows")]
        {
            let svc_running = relaydesk_core::platform::windows_service::is_service_running();
            self.sync_host_mode_locked(&mut guard, svc_running, cfg.direct_port);
        }
        match &mut *guard {
            ActiveHost::InProcess(rt) => rt.start(cfg.to_host_config()),
            #[cfg(target_os = "windows")]
            ActiveHost::WindowsService { direct_port } => {
                *direct_port = cfg.direct_port;
                relaydesk_core::platform::windows_service::request_service_reload()
            }
        }
    }

    fn stop_host(&self) {
        if let Ok(mut guard) = self.host.lock()
            && let ActiveHost::InProcess(rt) = &mut *guard
        {
            rt.stop();
        }
    }

    fn host_status(&self) -> HostStatus {
        match self.host.lock().as_deref() {
            Ok(ActiveHost::InProcess(rt)) => rt.status(),
            #[cfg(target_os = "windows")]
            Ok(ActiveHost::WindowsService { direct_port }) => {
                use relaydesk_core::platform::windows_service::query_service_status;
                use relaydesk_core::service_ipc::ServiceResponse;
                match query_service_status() {
                    Some(ServiceResponse::Status {
                        running: true,
                        worker_pid,
                        ..
                    }) => HostStatus::Running {
                        direct_port: *direct_port,
                        relay_connected: worker_pid.is_some(),
                        active_sessions: 0,
                    },
                    _ => HostStatus::Stopped,
                }
            }
            Err(_) => HostStatus::Stopped,
        }
    }

    fn latest_wayland_restore_token(&self) -> Option<String> {
        self.wayland_restore_token
            .lock()
            .ok()
            .and_then(|g| g.clone())
    }

    fn poll_host_state(&self, include_vdd: bool) -> HostPollSnapshot {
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
            let host_status = if let Ok(mut guard) = self.host.lock() {
                self.sync_host_mode_locked(&mut guard, svc_running, direct_port);
                if svc_running {
                    HostStatus::Running {
                        direct_port,
                        relay_connected: worker_pid.is_some(),
                        active_sessions: 0,
                    }
                } else if let ActiveHost::InProcess(rt) = &*guard {
                    rt.status()
                } else {
                    HostStatus::Stopped
                }
            } else {
                HostStatus::Stopped
            };
            let vdd_installed =
                include_vdd.then(relaydesk_core::platform::windows_vdd::is_vdd_driver_installed);
            HostPollSnapshot {
                host_status,
                service_running: svc_running,
                service_config_path: svc_cfg,
                vdd_installed,
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            HostPollSnapshot {
                host_status: self.host_status(),
                service_running: false,
                service_config_path: None,
                vdd_installed: include_vdd.then_some(false),
            }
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

    fn set_log_level(&self, level: &str) {
        match logging::reload_log_level(level) {
            Ok(()) => tracing::info!(level, "updated live log level"),
            Err(e) => tracing::warn!(level, error = %e, "failed to reload log level"),
        }
    }

    fn supports_windows_service(&self) -> bool {
        cfg!(target_os = "windows")
    }

    fn reload_windows_service(&self) -> Result<()> {
        #[cfg(target_os = "windows")]
        {
            relaydesk_core::platform::windows_service::request_service_reload()?;
            let cfg = AppConfig::load_or_default(&effective_startup_config_path(&self.config_path));
            if let Ok(mut guard) = self.host.lock()
                && let ActiveHost::WindowsService { direct_port } = &mut *guard
            {
                *direct_port = cfg.direct_port;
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
}

fn main() -> Result<()> {
    #[cfg(target_os = "windows")]
    relaydesk_core::platform::windows::enable_per_monitor_dpi_awareness();

    #[cfg(all(not(debug_assertions), target_os = "windows"))]
    attach_parent_console_if_cli();

    let cli = Cli::parse();

    let config_path = cli.config.unwrap_or_else(|| {
        if cli.service {
            AppConfig::shared_service_path()
        } else {
            AppConfig::default_path()
        }
    });
    let effective_cfg_path = effective_startup_config_path(&config_path);

    let startup_cfg = AppConfig::load_or_default(&effective_cfg_path);
    let env_rust_log = std::env::var("RUST_LOG").ok();
    let log_filter = logging::resolve_startup_log_filter(
        cli.log_level.as_deref(),
        env_rust_log.as_deref(),
        &startup_cfg.log_level,
        logging::APP_LOG_TARGETS,
    )?;
    let active_log_file = logging::init_logging(cli.log_output, log_filter, &effective_cfg_path);

    relaydesk_core::init_tls_provider();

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

    let rt = Arc::new(tokio::runtime::Runtime::new()?);

    if cli.host_only || cli.service_worker {
        return run_host_only(
            rt,
            effective_cfg_path,
            cli.test_pattern,
            cli.stop_event,
            cli.service_worker,
            cli.log_output,
            active_log_file,
        );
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

    let initial_dark = startup_cfg.dark_mode;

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

#[cfg(target_os = "windows")]
fn windows_runtime_icon_path() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let beside_exe = exe_dir.join("icon.ico");
    beside_exe.is_file().then_some(beside_exe)
}

fn run_desktop_gui(initial_dark: bool) -> Result<()> {
    #[cfg(any(
        target_os = "windows",
        all(target_os = "linux", feature = "linux-gui")
    ))]
    {
        let options = desktop_platform::AppOptions {
            title: "RelayDesk".to_owned(),
            app_id: "io.relaydesk.app".to_owned(),
            #[cfg(target_os = "windows")]
            icon: windows_runtime_icon_path(),
            single_instance: true,
            size: (1160, 740),
            appearance: if initial_dark {
                desktop_platform::Appearance::Dark
            } else {
                desktop_platform::Appearance::Light
            },
            limits: desktop_platform::Limits::standalone(),
            ..Default::default()
        };
        #[cfg(target_os = "windows")]
        d2d_video::register(&options.components);
        let _ = desktop_platform::run_app(
            desktop_platform::AppSource::Rust(desktop_platform::Root::of::<
                relaydesk_ui::RelayDeskApp,
            >()),
            options,
        );
        Ok(())
    }
    #[cfg(all(target_os = "linux", not(feature = "linux-gui")))]
    {
        let _ = initial_dark;
        anyhow::bail!(
            "relaydesk-app was built without a desktop GUI backend. On Linux, run with `--host-only` or rebuild with `--features linux-gui`."
        )
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = initial_dark;
        anyhow::bail!(
            "RelayDesk desktop GUI is currently supported on Windows and Linux only (OS '{}' is unsupported).",
            std::env::consts::OS
        )
    }
}

fn run_host_only(
    rt: Arc<tokio::runtime::Runtime>,
    config_path: PathBuf,
    test_pattern: bool,
    stop_event: Option<String>,
    service_worker: bool,
    log_output: LogOutput,
    active_log_file: Option<PathBuf>,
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
    let print_console_status = !service_worker && log_output == LogOutput::File;

    let res: Result<()> = rt.block_on(async move {
        let engine = HostEngine::start(host_cfg, backend).await?;
        info!(
            direct_port = engine.direct_port(),
            config = %config_path.display(),
            "RelayDesk host-only worker running (press Ctrl+C to stop)"
        );
        if print_console_status {
            let log_display = active_log_file
                .as_deref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "console".to_string());
            println!(
                "RelayDesk host-only running (port {}, log: {}, press Ctrl+C to stop)",
                engine.direct_port(),
                log_display
            );
        }
        wait_host_shutdown(stop_event).await;
        if tokio::time::timeout(std::time::Duration::from_secs(3), engine.stop_and_wait())
            .await
            .is_err()
        {
            tracing::warn!("timed out waiting for host engine shutdown; exiting anyway");
        }
        info!("RelayDesk host-only worker stopped");
        if print_console_status {
            println!("RelayDesk host-only stopped.");
        }
        Ok(())
    });
    if let Ok(runtime) = Arc::try_unwrap(rt) {
        runtime.shutdown_timeout(std::time::Duration::from_secs(2));
    }
    res
}

async fn wait_host_shutdown(stop_event: Option<String>) {
    #[cfg(target_os = "windows")]
    {
        let cli_stop_event = std::env::var("RELAYDESK_CLI_STOP_EVENT")
            .ok()
            .filter(|s| !s.is_empty());
        let mut ctrl_break = tokio::signal::windows::ctrl_break().ok();
        let mut ctrl_close = tokio::signal::windows::ctrl_close().ok();
        let ctrl_c_fut = async {
            if tokio::signal::ctrl_c().await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        let break_fut = async {
            if let Some(s) = ctrl_break.as_mut() {
                s.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let close_fut = async {
            if let Some(s) = ctrl_close.as_mut() {
                s.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        async fn wait_named_event(ev_name: Option<String>) {
            if let Some(name) = ev_name {
                let signaled = tokio::task::spawn_blocking(move || {
                    relaydesk_core::platform::windows_service::wait_for_stop_event(&name)
                })
                .await
                .unwrap_or(false);
                if signaled {
                    return;
                }
            }
            std::future::pending::<()>().await;
        }
        tokio::select! {
            _ = ctrl_c_fut => info!("received Ctrl+C, shutting down host-only worker"),
            _ = break_fut => info!("received Ctrl+Break, shutting down host-only worker"),
            _ = close_fut => info!("received console close, shutting down host-only worker"),
            _ = wait_named_event(stop_event) => info!("received graceful stop event from RelayDeskService"),
            _ = wait_named_event(cli_stop_event) => info!("received graceful stop event from CLI wrapper"),
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = stop_event;
        let _ = tokio::signal::ctrl_c().await;
        info!("received Ctrl+C, shutting down host-only worker");
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_log_level_with_host_only() {
        let cli = Cli::try_parse_from(["relaydesk-app", "--host-only", "--log-level", "debug"])
            .expect("CLI should parse --log-level");
        assert!(cli.host_only);
        assert_eq!(cli.log_level.as_deref(), Some("debug"));
        assert_eq!(cli.log_output, LogOutput::File);

        let console = Cli::try_parse_from(["relaydesk-app", "--host-only", "--log-output", "console"])
            .expect("CLI should parse --log-output console");
        assert_eq!(console.log_output, LogOutput::Console);

        let both = Cli::try_parse_from(["relaydesk-app", "--host-only", "--log-output", "both"])
            .expect("CLI should parse --log-output both");
        assert_eq!(both.log_output, LogOutput::Both);
    }
}
