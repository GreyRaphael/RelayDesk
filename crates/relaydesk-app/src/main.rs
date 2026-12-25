#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

mod app_view;
mod assets;
mod i18n;
mod key_grab;
mod terminal_view;
mod tray;
mod video_canvas;

use anyhow::Result;
use app_view::{AutoConnect, RelayDeskApp};
use clap::Parser;
use gpui_kit::*;
use relaydesk_core::{
    capture::ScreenCapturer,
    codec::{BgraFrame, EncoderConfig},
    config::AppConfig,
    host::{HostBackendFactory, HostConfig, HostEngine},
    input::InputInjector,
    platform::PlatformHostBackendFactory,
    transport::ws_client::ServerEndpoint,
};
use relaydesk_proto::{MouseButton as ProtoMouseButton, UnifiedKeyCode};
use std::path::PathBuf;
use std::sync::Arc;
use tracing::info;

#[derive(Debug, Parser)]
#[command(name = "relaydesk", about = "RelayDesk remote desktop client (GUI, --host-only, & Windows Service)")]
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

    /// Optional custom config file path (defaults to portable `config.json` next to the binary).
    #[arg(long)]
    config: Option<PathBuf>,
}

fn default_effective_config_path() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(path) =
            relaydesk_core::platform::windows_service::running_service_config_path()
        {
            return path;
        }
    }
    AppConfig::default_path()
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
/// invoking GDI/Display APIs. Without this, Windows DPI-virtualizes both 2K/4K viewer
/// windows (blurry bitmap scaling) and headless host GDI captures (shrunk virtual pixels).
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

fn main() -> Result<()> {
    #[cfg(target_os = "windows")]
    enable_per_monitor_dpi_awareness();

    #[cfg(all(not(debug_assertions), target_os = "windows"))]
    attach_parent_console_if_cli();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "relaydesk=info,relaydesk_core=info".into()),
        )
        .init();

    relaydesk_core::init_tls_provider();

    let cli = Cli::parse();

    if cli.install_service || cli.uninstall_service || cli.service || cli.install_vdd || cli.uninstall_vdd {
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

    let config_path = cli.config.unwrap_or_else(default_effective_config_path);
    let rt = Arc::new(tokio::runtime::Runtime::new()?);

    if cli.host_only || cli.service_worker {
        return run_host_only(rt, config_path, cli.test_pattern);
    }

    let auto_connect = if let Some(raw) = cli.connect_lan {
        let (ip, port) = match raw.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse::<u16>().unwrap_or(21121)),
            None => (raw, 21121),
        };
        Some(AutoConnect::Lan {
            ip,
            port,
            pin: cli.pin.clone(),
        })
    } else {
        cli.connect_relay
            .map(|device_id| AutoConnect::Relay { device_id })
    };

    let initial_cfg = AppConfig::load_or_default(&config_path);
    let initial_dark = initial_cfg.dark_mode;

    gpui_kit::application()
        .with_assets(assets::RelayDeskAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            gpui_kit::component::Theme::change(
                if initial_dark {
                    gpui_kit::component::ThemeMode::Dark
                } else {
                    gpui_kit::component::ThemeMode::Light
                },
                None,
                cx,
            );
            let initial_size = cx
                .primary_display()
                .map(|display| {
                    let b = display.visible_bounds();
                    let dw: f32 = b.size.width.into();
                    let dh: f32 = b.size.height.into();
                    let w = (dw * 0.74).clamp(960.0, 1440.0).min((dw - 40.0).max(800.0));
                    let h = (dh * 0.80).clamp(640.0, 920.0).min((dh - 40.0).max(560.0));
                    size(px(w), px(h))
                })
                .unwrap_or_else(|| size(px(1080.0), px(700.0)));
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    initial_size,
                    cx,
                ))),
                titlebar: Some(TitlebarOptions {
                    title: Some("RelayDesk".into()),
                    ..Default::default()
                }),
                ..WindowOptions::default()
            };
            let rt_clone = Arc::clone(&rt);
            let cfg_path = config_path.clone();
            let auto_conn = auto_connect.clone();
            gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| RelayDeskApp::new(rt_clone, cfg_path, auto_conn, window, cx))
            })
            .detach_and_log_err(cx);
        });

    Ok(())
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

    let server = (!config.server_host.is_empty()).then(|| ServerEndpoint {
        host: config.server_host.clone(),
        use_tls: config.use_tls,
        http_proxy: config.http_proxy.clone(),
    });

    let host_cfg = HostConfig {
        device_id: config.device_id.clone(),
        device_name: config.device_name.clone(),
        server,
        auth_token: config.auth_token.clone(),
        direct_port: config.direct_port,
        direct_token: config.direct_token.clone(),
        encoder_cfg: EncoderConfig {
            bitrate_bps: config.bitrate_bps,
            max_fps: config.max_fps as f32,
            skip_identical_frames: true,
            preference: config.codec_preference,
        },
        enable_lan_discovery: true,
        advertise_lan: true,
        privacy_blackout: config.privacy_blackout,
        virtual_display: config.virtual_display,
    };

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
