mod app_view;
mod video_canvas;

use anyhow::Result;
use app_view::RelayDeskApp;
use clap::Parser;
use gpui_kit::*;
use relaydesk_core::{
    codec::EncoderConfig,
    config::AppConfig,
    host::{HostConfig, HostEngine},
    platform::PlatformHostBackendFactory,
    transport::ws_client::ServerEndpoint,
};
use std::path::PathBuf;
use std::sync::Arc;
use tracing::info;

#[derive(Debug, Parser)]
#[command(name = "relaydesk", about = "RelayDesk remote desktop client (GUI & --host-only worker)")]
struct Cli {
    /// Run headless host agent without GUI (also serves as the Phase-2 Windows Service worker entrypoint).
    #[arg(long)]
    host_only: bool,

    /// Optional custom config file path.
    #[arg(long)]
    config: Option<PathBuf>,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "relaydesk=info,relaydesk_core=info".into()),
        )
        .init();

    relaydesk_core::init_tls_provider();

    let cli = Cli::parse();
    let config_path = cli.config.unwrap_or_else(AppConfig::default_path);
    let rt = Arc::new(tokio::runtime::Runtime::new()?);

    if cli.host_only {
        return run_host_only(rt, config_path);
    }

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(1120.0), px(720.0)),
                    cx,
                ))),
                ..WindowOptions::default()
            };
            let rt_clone = Arc::clone(&rt);
            let cfg_path = config_path.clone();
            gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| RelayDeskApp::new(rt_clone, cfg_path, window, cx))
            })
            .detach_and_log_err(cx);
        });

    Ok(())
}

fn run_host_only(rt: Arc<tokio::runtime::Runtime>, config_path: PathBuf) -> Result<()> {
    let config = AppConfig::load_or_default(&config_path);
    let save_path = config_path.clone();
    let backend = Arc::new(PlatformHostBackendFactory::new(
        rt.handle().clone(),
        config.wayland_restore_token.clone(),
        Some(Arc::new(move |new_tok| {
            let mut updated = AppConfig::load_or_default(&save_path);
            updated.wayland_restore_token = Some(new_tok);
            let _ = updated.save(&save_path);
        })),
    ));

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
        },
        enable_lan_discovery: true,
        advertise_lan: true,
    };

    rt.block_on(async move {
        let engine = HostEngine::start(host_cfg, backend).await?;
        info!(
            direct_port = engine.direct_port(),
            "RelayDesk host-only worker running (press Ctrl+C to stop)"
        );
        tokio::signal::ctrl_c().await?;
        engine.stop();
        Ok(())
    })
}
