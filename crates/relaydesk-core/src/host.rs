use crate::capture::{CursorUpdate, ScreenCapturer};
use crate::clipboard::{ClipboardChange, ClipboardWorker};
use crate::codec::{EncoderConfig, create_encoder};
use crate::file_transfer::{FileTransferEngine, TransferEvent};
use crate::input::InputInjector;
use crate::platform::privacy::PrivacyBlackoutGuard;
use crate::terminal::HostTerminalManager;
use crate::transport::{
    DualSessionTransport,
    lan::{DirectTcpListener, local_lan_ipv4s, spawn_lan_discovery_responder},
    ws_client::{ServerEndpoint, connect_relay_session, connect_ws_endpoint},
};
use crate::tunnel::HostTunnelManager;
use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use relaydesk_proto::{
    AgentToServer, ControlMsg, FileTransferPurpose, PROTOCOL_VERSION, ServerToAgent, WireFrame,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const MAX_INFLIGHT_PINGS: usize = 3;

#[derive(Debug, Clone)]
pub struct HostConfig {
    pub device_id: String,
    pub device_name: String,
    pub server: Option<ServerEndpoint>,
    pub auth_token: Option<String>,
    pub direct_port: u16,
    pub direct_token: Option<String>,
    pub encoder_cfg: EncoderConfig,
    pub enable_lan_discovery: bool,
    /// Report local LAN IPs to the relay server so same-LAN viewers auto-upgrade to direct TCP.
    pub advertise_lan: bool,
    /// Black out local physical monitor(s) while at least one viewer session is active.
    pub privacy_blackout: bool,
    /// Automatically plug in a Windows virtual display when no physical monitor is detected.
    pub virtual_display: bool,
}

/// Reference-counted RAII coordinator ensuring privacy blackout activates when the first
/// viewer connects and immediately restores the physical screen when the last viewer leaves.
struct PrivacyCoordinator {
    enabled: bool,
    state: Mutex<(usize, Option<PrivacyBlackoutGuard>)>,
}

impl PrivacyCoordinator {
    fn new(enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            enabled,
            state: Mutex::new((0, None)),
        })
    }

    fn acquire(self: &Arc<Self>) -> SessionPrivacyGuard {
        if self.enabled
            && let Ok(mut g) = self.state.lock() {
                g.0 += 1;
                if g.0 == 1 && g.1.is_none() {
                    g.1 = Some(PrivacyBlackoutGuard::activate());
                }
            }
        SessionPrivacyGuard {
            coord: Arc::clone(self),
        }
    }
}

struct SessionPrivacyGuard {
    coord: Arc<PrivacyCoordinator>,
}

impl Drop for SessionPrivacyGuard {
    fn drop(&mut self) {
        if self.coord.enabled
            && let Ok(mut g) = self.coord.state.lock() {
                g.0 = g.0.saturating_sub(1);
                if g.0 == 0 {
                    g.1 = None;
                }
            }
    }
}

pub use crate::HostStatus;

/// Factory creating OS capture + input handles on demand when a viewer connects.
pub trait HostBackendFactory: Send + Sync + 'static {
    fn create_session_io(&self) -> Result<(Box<dyn ScreenCapturer>, Box<dyn InputInjector>)>;
}

/// Runtime boundary decoupling the GUI from how the host agent executes.
/// - MVP: `InProcessHostRuntime` runs `HostEngine` directly inside the app process (or `--host-only`).
/// - Phase 2: `IpcHostRuntime` delegates to a Windows Session-0 Service for lock-screen / UAC support.
pub trait HostRuntime: Send {
    fn start(&mut self, cfg: HostConfig) -> Result<()>;
    fn stop(&mut self);
    fn status(&self) -> HostStatus;
}

/// Running host engine handle; dropping or calling `stop()` cleanly shuts down background tasks.
pub struct HostEngine {
    direct_port: u16,
    direct_listener: DirectTcpListener,
    discovery: Option<crate::transport::lan::LanDiscoveryHandle>,
    shutdown_tx: watch::Sender<bool>,
    relay_connected: Arc<AtomicBool>,
    active_sessions: Arc<AtomicUsize>,
}

impl HostEngine {
    pub async fn start(cfg: HostConfig, backend: Arc<dyn HostBackendFactory>) -> Result<Self> {
        #[cfg(target_os = "windows")]
        crate::platform::windows_vdd::set_auto_virtual_display(true);

        let (direct_listener, mut standalone_direct_rx) =
            DirectTcpListener::bind(cfg.direct_port, cfg.direct_token.clone()).await?;
        let actual_port = direct_listener.port();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let relay_connected = Arc::new(AtomicBool::new(false));
        let active_sessions = Arc::new(AtomicUsize::new(0));
        let privacy_coord = PrivacyCoordinator::new(cfg.privacy_blackout);

        // Optional UDP LAN discovery responder (owned directly so stop_and_wait awaits socket drop).
        let discovery = if cfg.enable_lan_discovery {
            let pin_configured = cfg.direct_token.as_deref().is_some_and(|t| !t.is_empty());
            spawn_lan_discovery_responder(
                cfg.device_id.clone(),
                cfg.device_name.clone(),
                std::env::consts::OS.to_string(),
                actual_port,
                pin_configured,
            )
            .await
        } else {
            None
        };

        // Standalone zero-relay LAN direct acceptor
        {
            let mut sd = shutdown_rx.clone();
            let backend_lan = Arc::clone(&backend);
            let sessions_cnt = Arc::clone(&active_sessions);
            let privacy_lan = Arc::clone(&privacy_coord);
            let cfg_enc = cfg.encoder_cfg;
            let host_name = cfg.device_name.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = sd.changed() => break,
                        maybe_transport = standalone_direct_rx.recv() => {
                            let Some(transport) = maybe_transport else { break };
                            let b = Arc::clone(&backend_lan);
                            let sc = Arc::clone(&sessions_cnt);
                            let pc = Arc::clone(&privacy_lan);
                            let hn = host_name.clone();
                            let sess_sd = sd.clone();
                            tokio::spawn(async move {
                                sc.fetch_add(1, Ordering::Relaxed);
                                let _privacy_guard = pc.acquire();
                                if let Err(e) = run_host_session_with_shutdown(transport, b, cfg_enc, &hn, sess_sd).await {
                                    warn!(error = %e, "LAN direct host session ended with error");
                                }
                                sc.fetch_sub(1, Ordering::Relaxed);
                            });
                        }
                    }
                }
            });
        }

        // Relay agent registration & invite loop (when server + token are configured)
        if let (Some(endpoint), Some(auth_token)) = (cfg.server.clone(), cfg.auth_token.clone()) {
            let sd = shutdown_rx.clone();
            let rc = Arc::clone(&relay_connected);
            let sc = Arc::clone(&active_sessions);
            let pc = Arc::clone(&privacy_coord);
            let listener = direct_listener.clone();
            let b = Arc::clone(&backend);
            tokio::spawn(async move {
                run_agent_loop(cfg, endpoint, auth_token, actual_port, listener, b, rc, sc, pc, sd)
                    .await;
            });
        }

        Ok(Self {
            direct_port: actual_port,
            direct_listener,
            discovery,
            shutdown_tx,
            relay_connected,
            active_sessions,
        })
    }

    pub fn direct_port(&self) -> u16 {
        self.direct_port
    }

    pub fn status(&self) -> HostStatus {
        if *self.shutdown_tx.borrow() {
            HostStatus::Stopped
        } else {
            HostStatus::Running {
                direct_port: self.direct_port,
                relay_connected: self.relay_connected.load(Ordering::Relaxed),
                active_sessions: self.active_sessions.load(Ordering::Relaxed),
            }
        }
    }

    pub fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
        self.direct_listener.shutdown();
        if let Some(d) = &self.discovery {
            d.abort();
        }
    }

    /// Stop the engine and wait until both TCP direct and UDP discovery sockets have closed.
    pub async fn stop_and_wait(&self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(d) = &self.discovery {
            tokio::join!(self.direct_listener.shutdown_and_wait(), d.shutdown_and_wait());
        } else {
            self.direct_listener.shutdown_and_wait().await;
        }
    }
}

impl Drop for HostEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Default MVP `HostRuntime` running `HostEngine` in-process on a provided Tokio runtime handle.
pub struct InProcessHostRuntime {
    rt: tokio::runtime::Handle,
    backend: Arc<dyn HostBackendFactory>,
    engine: Option<HostEngine>,
}

impl InProcessHostRuntime {
    pub fn new(rt: tokio::runtime::Handle, backend: Arc<dyn HostBackendFactory>) -> Self {
        Self {
            rt,
            backend,
            engine: None,
        }
    }
}

impl HostRuntime for InProcessHostRuntime {
    fn start(&mut self, cfg: HostConfig) -> Result<()> {
        let old = self.engine.take();
        let backend = Arc::clone(&self.backend);
        let engine = self.rt.block_on(async move {
            if let Some(old) = old {
                old.stop_and_wait().await;
            }
            HostEngine::start(cfg, backend).await
        })?;
        self.engine = Some(engine);
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(engine) = self.engine.take() {
            self.rt.block_on(engine.stop_and_wait());
        }
    }

    fn status(&self) -> HostStatus {
        self.engine
            .as_ref()
            .map(HostEngine::status)
            .unwrap_or(HostStatus::Stopped)
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_agent_loop(
    cfg: HostConfig,
    endpoint: ServerEndpoint,
    auth_token: String,
    actual_port: u16,
    direct_listener: DirectTcpListener,
    backend: Arc<dyn HostBackendFactory>,
    relay_connected: Arc<AtomicBool>,
    active_sessions: Arc<AtomicUsize>,
    privacy_coord: Arc<PrivacyCoordinator>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut backoff = Duration::from_secs(1);

    loop {
        if *shutdown.borrow() {
            break;
        }
        match connect_ws_endpoint(&endpoint, "/ws/agent", Some(&auth_token)).await {
            Ok(mut ws) => {
                backoff = Duration::from_secs(1);
                let register = AgentToServer::Register {
                    device_id: cfg.device_id.clone(),
                    name: cfg.device_name.clone(),
                    os: std::env::consts::OS.to_string(),
                    lan_addrs: if cfg.advertise_lan {
                        local_lan_ipv4s()
                    } else {
                        Vec::new()
                    },
                    direct_port: cfg.advertise_lan.then_some(actual_port),
                };
                if let Ok(text) = serde_json::to_string(&register) {
                    if ws.send(Message::Text(text.into())).await.is_err() {
                        continue;
                    }
                    let _ = ws.flush().await;
                }
                relay_connected.store(true, Ordering::Relaxed);
                info!(device = %cfg.device_name, "host connected to relay");

                let mut hb = tokio::time::interval(HEARTBEAT_INTERVAL);
                hb.tick().await;
                let mut inflight_pings: usize = 0;

                loop {
                    tokio::select! {
                        _ = shutdown.changed() => {
                            let _ = ws.close(None).await;
                            relay_connected.store(false, Ordering::Relaxed);
                            return;
                        }
                        _ = hb.tick() => {
                            if inflight_pings >= MAX_INFLIGHT_PINGS {
                                warn!("relay heartbeat timed out; reconnecting");
                                break;
                            }
                            inflight_pings += 1;
                            if let Ok(txt) = serde_json::to_string(&AgentToServer::Heartbeat) {
                                if ws.send(Message::Text(txt.into())).await.is_err() {
                                    break;
                                }
                                let _ = ws.flush().await;
                            }
                        }
                        msg = ws.next() => {
                            match msg {
                                Some(Ok(Message::Text(txt))) => {
                                    match serde_json::from_str::<ServerToAgent>(&txt) {
                                        Ok(ServerToAgent::Pong) => {
                                            inflight_pings = 0;
                                        }
                                        Ok(ServerToAgent::Registered { .. }) => {
                                            debug!("relay registration acknowledged");
                                        }
                                        Ok(ServerToAgent::SessionInvite {
                                            session_id,
                                            session_token,
                                            viewer_name,
                                        }) => {
                                            info!(%session_id, %viewer_name, "received session invite");
                                            let ep = endpoint.clone();
                                            let dl = direct_listener.clone();
                                            let b = Arc::clone(&backend);
                                            let sc = Arc::clone(&active_sessions);
                                            let pc = Arc::clone(&privacy_coord);
                                            let enc_cfg = cfg.encoder_cfg;
                                            let hn = cfg.device_name.clone();
                                            let sess_sd = shutdown.clone();
                                            tokio::spawn(async move {
                                                sc.fetch_add(1, Ordering::Relaxed);
                                                let _privacy_guard = pc.acquire();
                                                if let Err(e) = accept_invited_session(
                                                    ep, dl, session_id, session_token, b, enc_cfg, &hn, sess_sd
                                                ).await {
                                                    warn!(error = %e, "invited session ended");
                                                }
                                                sc.fetch_sub(1, Ordering::Relaxed);
                                            });
                                        }
                                        Ok(ServerToAgent::Error { message }) => {
                                            warn!(%message, "relay error message");
                                        }
                                        Err(e) => {
                                            warn!(error = %e, "failed to parse server agent message");
                                        }
                                    }
                                }
                                Some(Ok(Message::Close(_))) | None => break,
                                Some(Err(e)) => {
                                    warn!(error = %e, "relay agent websocket error");
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                }
                relay_connected.store(false, Ordering::Relaxed);
            }
            Err(e) => {
                warn!(error = %e, retry_secs = backoff.as_secs(), "failed to connect to relay");
            }
        }

        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

/// Race LAN direct upgrade vs WSS relay so LAN traffic stays off the VPS while
/// off-LAN viewers connect over WSS without any extra round-trip.
#[allow(clippy::too_many_arguments)]
async fn accept_invited_session(
    endpoint: ServerEndpoint,
    direct_listener: DirectTcpListener,
    session_id: String,
    session_token: String,
    backend: Arc<dyn HostBackendFactory>,
    enc_cfg: EncoderConfig,
    hostname: &str,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let lan_rx = direct_listener
        .register_invite_token(session_token.clone())
        .await;

    let mut relay_transport =
        connect_relay_session(&endpoint, &session_id, &session_token, "host").await?;

    // Wait for either a LAN direct viewer OR the first control message arriving on the relay channel.
    let chosen: DualSessionTransport = tokio::select! {
        lan_res = lan_rx => {
            if let Ok(lan_t) = lan_res {
                info!(%session_id, "session upgraded to LAN direct");
                lan_t
            } else {
                relay_transport
            }
        }
        first_ctrl = tokio::time::timeout(Duration::from_secs(15), relay_transport.ctrl.rx.recv()) => {
            direct_listener.remove_invite_token(&session_token).await;
            match first_ctrl {
                Ok(Ok(Some(_first_msg))) => {
                    info!(%session_id, "session running over WSS relay");
                    relay_transport
                }
                _ => {
                    anyhow::bail!("viewer never completed session handshake");
                }
            }
        }
    };

    run_host_session_with_shutdown(chosen, backend, enc_cfg, hostname, shutdown).await
}

pub async fn run_host_session(
    transport: DualSessionTransport,
    backend: Arc<dyn HostBackendFactory>,
    enc_cfg: EncoderConfig,
    hostname: &str,
) -> Result<()> {
    let (_tx, rx) = watch::channel(false);
    run_host_session_with_shutdown(transport, backend, enc_cfg, hostname, rx).await
}

fn build_display_list(capturer: &dyn ScreenCapturer) -> ControlMsg {
    ControlMsg::DisplayList {
        displays: capturer.displays(),
        active_index: capturer.active_display_index(),
        modes: capturer.available_resolutions(),
        is_headless: capturer.is_headless(),
    }
}

async fn run_host_session_with_shutdown(
    mut transport: DualSessionTransport,
    backend: Arc<dyn HostBackendFactory>,
    enc_cfg: EncoderConfig,
    hostname: &str,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    // Run platform backend initialization on a blocking thread so neither Linux Wayland
    // portal approval dialogs (`block_on` inside ashpd) nor Windows DXGI/GDI setup ever
    // block or panic inside a Tokio async worker thread.
    let backend_init = Arc::clone(&backend);
    let (mut capturer, mut injector) =
        tokio::task::spawn_blocking(move || backend_init.create_session_io())
            .await
            .map_err(|e| anyhow::anyhow!("host backend init task failed: {e}"))??;
    let (init_w, init_h) = capturer.dimensions();
    let init_headless = capturer.is_headless();
    let init_display_list = build_display_list(capturer.as_ref());
    let init_display_count = match &init_display_list {
        ControlMsg::DisplayList { displays, .. } => displays.len(),
        _ => 0,
    };

    transport
        .ctrl
        .tx
        .send(&WireFrame::Control(ControlMsg::SessionHello {
            protocol_version: PROTOCOL_VERSION,
            width: init_w,
            height: init_h,
            hostname: hostname.to_string(),
            os: std::env::consts::OS.to_string(),
        }))
        .await?;
    transport
        .ctrl
        .tx
        .send(&WireFrame::Control(init_display_list))
        .await?;

    let force_idr = Arc::new(AtomicBool::new(true));
    let target_bitrate = Arc::new(AtomicU32::new(enc_cfg.bitrate_bps));
    let target_fps = Arc::new(AtomicU8::new((enc_cfg.max_fps.round() as u8).clamp(5, 120)));
    let pending_display = Arc::new(AtomicI32::new(-1));
    let pending_resolution: Arc<Mutex<Option<(u32, u32)>>> = Arc::new(Mutex::new(None));
    let stream_paused = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::new(AtomicBool::new(false));

    // Bounded channels between blocking capture/encode thread and async senders.
    let (video_tx, mut video_rx) = mpsc::channel::<WireFrame>(4);
    let (cap_ctrl_tx, mut cap_ctrl_rx) = mpsc::channel::<ControlMsg>(64);

    let force_idr_cap = Arc::clone(&force_idr);
    let bitrate_cap = Arc::clone(&target_bitrate);
    let fps_cap = Arc::clone(&target_fps);
    let display_cap = Arc::clone(&pending_display);
    let res_req_cap = Arc::clone(&pending_resolution);
    let paused_cap = Arc::clone(&stream_paused);
    let stop_cap = Arc::clone(&stop_flag);

    let capture_thread = std::thread::spawn(move || {
        // When the OS capturer already filters idle frames (Windows DXGI `LastPresentTime`),
        // skip the encoder's redundant 8–33 MB full-frame memcmp + memcpy on every frame.
        let mut effective_enc_cfg = enc_cfg;
        if capturer.reports_idle_frames() {
            effective_enc_cfg.skip_identical_frames = false;
        }
        let (mut encoder, mut backend_kind) = match create_encoder(effective_enc_cfg) {
            Ok(pair) => pair,
            Err(e) => {
                warn!(error = %e, "failed to initialize requested H.264 encoder; falling back to OpenH264");
                (
                    Box::new(crate::codec::OpenH264Encoder::new(effective_enc_cfg))
                        as Box<dyn crate::codec::VideoEncoder>,
                    crate::codec::CodecBackend::OpenH264,
                )
            }
        };
        info!(encoder = backend_kind.label(), "host H.264 encoder started");
        let mut applied_bitrate = effective_enc_cfg.bitrate_bps;
        let mut cached_frame: Option<crate::codec::BgraFrame> = None;
        let mut emitted_any_packet = false;
        let mut consecutive_encode_errors: u32 = 0;
        let mut prime_frames_left: u8 = 0;
        let mut last_headless = init_headless;
        let mut last_dims = (init_w, init_h);
        let mut last_display_count = init_display_count;
        let mut last_display_count_check = Instant::now();

        while !stop_cap.load(Ordering::Relaxed) {
            if paused_cap.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            let loop_start = Instant::now();
            let desired_bps = bitrate_cap.load(Ordering::Relaxed);
            if desired_bps != applied_bitrate {
                encoder.set_bitrate(desired_bps);
                applied_bitrate = desired_bps;
            }
            let cur_fps = fps_cap.load(Ordering::Relaxed).clamp(5, 120) as f32;
            let frame_interval = Duration::from_secs_f32(1.0 / cur_fps);

            let req_display = display_cap.swap(-1, Ordering::AcqRel);
            if req_display >= 0 {
                if let Err(e) = capturer.select_display(req_display as u32) {
                    warn!(display = req_display, error = %e, "failed to switch display");
                } else {
                    if let Some(old) = cached_frame.take() {
                        capturer.recycle_frame(old);
                    }
                    force_idr_cap.store(true, Ordering::Release);
                    last_headless = capturer.is_headless();
                    last_dims = capturer.dimensions();
                    let dl = build_display_list(capturer.as_ref());
                    if let ControlMsg::DisplayList { displays, .. } = &dl {
                        last_display_count = displays.len();
                    }
                    last_display_count_check = Instant::now();
                    let _ = cap_ctrl_tx.try_send(dl);
                }
            }

            let req_res = res_req_cap.lock().ok().and_then(|mut slot| slot.take());
            if let Some((rw, rh)) = req_res {
                match capturer.set_resolution(rw, rh) {
                    Ok(()) => {
                        if let Some(old) = cached_frame.take() {
                            capturer.recycle_frame(old);
                        }
                        force_idr_cap.store(true, Ordering::Release);
                        let (cw, ch) = capturer.dimensions();
                        last_headless = capturer.is_headless();
                        last_dims = (cw, ch);
                        let dl = build_display_list(capturer.as_ref());
                        if let ControlMsg::DisplayList { displays, .. } = &dl {
                            last_display_count = displays.len();
                        }
                        last_display_count_check = Instant::now();
                        let _ = cap_ctrl_tx.try_send(dl);
                        let _ = cap_ctrl_tx.try_send(ControlMsg::ResolutionChanged {
                            ok: true,
                            width: cw,
                            height: ch,
                            error: None,
                        });
                    }
                    Err(e) => {
                        warn!(width = rw, height = rh, error = %e, "failed to set display resolution");
                        let (cw, ch) = capturer.dimensions();
                        let _ = cap_ctrl_tx.try_send(ControlMsg::ResolutionChanged {
                            ok: false,
                            width: cw,
                            height: ch,
                            error: Some(e.to_string()),
                        });
                    }
                }
            }

            let frame_to_encode = match capturer.capture_frame() {
                Ok(Some(bgra)) => {
                    if let Some(old) = cached_frame.replace(bgra) {
                        capturer.recycle_frame(old);
                    }
                    cached_frame.as_ref()
                }
                Ok(None) => {
                    // When the desktop is idle (e.g. DXGI wait timeout), still satisfy explicit
                    // keyframe requests or async hardware MFT priming from the cached last frame.
                    if force_idr_cap.load(Ordering::Acquire) || prime_frames_left > 0 {
                        cached_frame.as_ref()
                    } else {
                        None
                    }
                }
                Err(e) => {
                    warn!(error = %e, "screen capture error");
                    std::thread::sleep(Duration::from_millis(100));
                    None
                }
            };

            let cur_headless = capturer.is_headless();
            let cur_dims = capturer.dimensions();
            let mut display_changed = cur_headless != last_headless || cur_dims != last_dims;
            let mut cur_display_count = last_display_count;
            if display_changed || last_display_count_check.elapsed() >= Duration::from_secs(1) {
                last_display_count_check = Instant::now();
                cur_display_count = capturer.displays().len();
                if cur_display_count != last_display_count {
                    display_changed = true;
                }
            }
            if display_changed
                && cap_ctrl_tx
                    .try_send(build_display_list(capturer.as_ref()))
                    .is_ok()
            {
                last_headless = cur_headless;
                last_dims = cur_dims;
                last_display_count = cur_display_count;
            }

            for upd in capturer.take_cursor_updates() {
                let msg = match upd {
                    CursorUpdate::Shape(s) => ControlMsg::CursorShape {
                        width: s.width,
                        height: s.height,
                        hotspot_x: s.hotspot_x,
                        hotspot_y: s.hotspot_y,
                        bgra: s.bgra,
                    },
                    CursorUpdate::Position {
                        x_norm,
                        y_norm,
                        visible,
                    } => ControlMsg::CursorPos {
                        x_norm,
                        y_norm,
                        visible,
                    },
                };
                let _ = cap_ctrl_tx.try_send(msg);
            }

            if let Some(bgra) = frame_to_encode {
                let idr = force_idr_cap.swap(false, Ordering::AcqRel);
                let mut encode_res = encoder.encode(bgra, idr);

                // Runtime fallback: if a hardware encoder fails in `Auto` mode (e.g. driver
                // rejects input media type or CPU buffers), transparently switch to OpenH264.
                if let Err(ref e) = encode_res {
                    consecutive_encode_errors = consecutive_encode_errors.saturating_add(1);
                    let should_fallback = effective_enc_cfg.preference
                        == crate::codec::CodecPreference::Auto
                        && backend_kind != crate::codec::CodecBackend::OpenH264
                        && (!emitted_any_packet || consecutive_encode_errors >= 3);
                    if should_fallback {
                        warn!(
                            encoder = backend_kind.label(),
                            error = %e,
                            "hardware H.264 encoder failed at runtime; falling back to OpenH264"
                        );
                        let mut sw_cfg = effective_enc_cfg;
                        sw_cfg.bitrate_bps = applied_bitrate;
                        encoder = Box::new(crate::codec::OpenH264Encoder::new(sw_cfg));
                        backend_kind = crate::codec::CodecBackend::OpenH264;
                        consecutive_encode_errors = 0;
                        prime_frames_left = 0;
                        encode_res = encoder.encode(bgra, true);
                    }
                }

                match encode_res {
                    Ok(Some(pkt)) => {
                        emitted_any_packet = true;
                        consecutive_encode_errors = 0;
                        prime_frames_left = 0;
                        let ts = now_ms();
                        let wf = WireFrame::Video(pkt.into_video_frame(ts));
                        if video_tx.try_send(wf).is_err() {
                            // Network backpressure: drop frame and request an IDR once queue clears.
                            force_idr_cap.store(true, Ordering::Release);
                        }
                    }
                    Ok(None) => {
                        consecutive_encode_errors = 0;
                        if idr {
                            // Async HW encoders may buffer the first keyframe until 1–3 more frames
                            // are fed; prime using the cached frame even on a static desktop.
                            prime_frames_left = 4;
                        } else {
                            prime_frames_left = prime_frames_left.saturating_sub(1);
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, "video encode error");
                    }
                }
            }

            let elapsed = loop_start.elapsed();
            if elapsed < frame_interval {
                std::thread::sleep(frame_interval - elapsed);
            }
        }
    });

    let mut video_sender = transport.video.tx;
    let video_send_task = tokio::spawn(async move {
        while let Some(wf) = video_rx.recv().await {
            if video_sender.send(&wf).await.is_err() {
                break;
            }
        }
    });

    let mut ctrl_tx = transport.ctrl.tx;
    let mut ctrl_rx = transport.ctrl.rx;
    let (clipboard, mut clip_rx) = ClipboardWorker::spawn();
    let mut clip_open = true;
    let mut cap_ctrl_open = true;
    let (aux_ctrl_tx, mut aux_ctrl_rx) = mpsc::channel::<ControlMsg>(256);
    let mut aux_ctrl_open = true;
    let mut file_engine = FileTransferEngine::new();
    let mut term_mgr = HostTerminalManager::new(aux_ctrl_tx.clone());
    let mut tunnel_mgr = HostTunnelManager::new(aux_ctrl_tx);
    let mut next_transfer_id: u64 = 1_000_000;
    let mut last_input_notice_at: Option<Instant> = None;

    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            _ = shutdown.changed() => break,
            maybe_cap = cap_ctrl_rx.recv(), if cap_ctrl_open => {
                let Some(cap_msg) = maybe_cap else {
                    cap_ctrl_open = false;
                    continue;
                };
                if ctrl_tx.send(&WireFrame::Control(cap_msg)).await.is_err() {
                    break;
                }
            }
            maybe_aux = aux_ctrl_rx.recv(), if aux_ctrl_open => {
                let Some(aux_msg) = maybe_aux else {
                    aux_ctrl_open = false;
                    continue;
                };
                if ctrl_tx.send(&WireFrame::Control(aux_msg)).await.is_err() {
                    break;
                }
            }
            maybe_change = clip_rx.recv(), if clip_open => {
                let Some(change) = maybe_change else {
                    clip_open = false;
                    continue;
                };
                match change {
                    ClipboardChange::Text(text) => {
                        if ctrl_tx.send(&WireFrame::Control(ControlMsg::ClipboardText { text })).await.is_err() {
                            break;
                        }
                    }
                    ClipboardChange::ImagePng(png) => {
                        if ctrl_tx.send(&WireFrame::Control(ControlMsg::ClipboardImage { png })).await.is_err() {
                            break;
                        }
                    }
                    ClipboardChange::Files { paths, truncated } => {
                        if truncated > 0 {
                            warn!(
                                kept = paths.len(),
                                skipped = truncated,
                                "host clipboard file selection truncated at 20 files"
                            );
                        }
                        let batch_id = now_ms();
                        let batch_total = paths.len() as u32;
                        let purpose = FileTransferPurpose::ClipboardStage {
                            batch_id,
                            batch_total,
                        };
                        let mut failed = false;
                        for path in paths {
                            let mut alloc = || {
                                next_transfer_id += 1;
                                next_transfer_id
                            };
                            let (msgs, _) = file_engine.enqueue_outgoing_path(
                                &mut alloc,
                                &path,
                                String::new(),
                                purpose,
                                relaydesk_proto::FileConflictPolicy::Rename,
                                false,
                            );
                            for m in msgs {
                                if ctrl_tx.send(&WireFrame::Control(m)).await.is_err() {
                                    failed = true;
                                    break;
                                }
                            }
                            if failed {
                                break;
                            }
                        }
                        if failed {
                            break;
                        }
                    }
                }
            }
            incoming = ctrl_rx.recv() => {
                match incoming {
                    Ok(Some(WireFrame::Control(msg))) => match msg {
                        ControlMsg::RequestKeyframe => {
                            force_idr.store(true, Ordering::Release);
                        }
                        ControlMsg::SetStreamPaused { paused } => {
                            stream_paused.store(paused, Ordering::Release);
                            if !paused {
                                force_idr.store(true, Ordering::Release);
                            }
                        }
                        ControlMsg::SelectDisplay { index } => {
                            pending_display.store(index as i32, Ordering::Release);
                        }
                        ControlMsg::SetResolution { width, height } => {
                            if let Ok(mut slot) = pending_resolution.lock() {
                                *slot = Some((width, height));
                            }
                        }
                        ControlMsg::SetQuality {
                            bitrate_bps,
                            max_fps,
                        } => {
                            target_bitrate.store(bitrate_bps.clamp(250_000, 20_000_000), Ordering::Relaxed);
                            if max_fps > 0 {
                                target_fps.store(max_fps.clamp(5, 120), Ordering::Relaxed);
                            }
                        }
                        ControlMsg::ClipboardText { text } => {
                            clipboard.apply_text(text);
                        }
                        ControlMsg::ClipboardImage { png } => {
                            clipboard.apply_image_png(png);
                        }
                        ControlMsg::Ping(ts) => {
                            if ctrl_tx.send(&WireFrame::Control(ControlMsg::Pong(ts))).await.is_err() {
                                break;
                            }
                        }
                        msg @ (ControlMsg::FileListRequest { .. }
                        | ControlMsg::FileMkdirRequest { .. }
                        | ControlMsg::FileRenameRequest { .. }
                        | ControlMsg::FileDeleteRequest { .. }
                        | ControlMsg::FileDownloadRequest { .. }
                        | ControlMsg::FileTransferStart { .. }
                        | ControlMsg::FileTransferChunk { .. }
                        | ControlMsg::FileTransferAck { .. }
                        | ControlMsg::FileTransferFinish { .. }
                        | ControlMsg::FileTransferCancel { .. }) => {
                            let (replies, events) = file_engine.handle_message(msg);
                            for ev in events {
                                if let TransferEvent::ClipboardFilesReady(paths) = ev {
                                    clipboard.apply_files(paths);
                                }
                            }
                            let mut failed = false;
                            for r in replies {
                                if ctrl_tx.send(&WireFrame::Control(r)).await.is_err() {
                                    failed = true;
                                    break;
                                }
                            }
                            if failed {
                                break;
                            }
                        }
                        ControlMsg::TerminalOpen { id, cols, rows } => {
                            term_mgr.open(id, cols, rows);
                        }
                        ControlMsg::TerminalInput { id, data } => {
                            term_mgr.write(id, &data);
                        }
                        ControlMsg::TerminalResize { id, cols, rows } => {
                            term_mgr.resize(id, cols, rows);
                        }
                        ControlMsg::TerminalClose { id } => {
                            term_mgr.close(id);
                        }
                        msg @ (ControlMsg::TunnelOpen { .. }
                        | ControlMsg::TunnelData { .. }
                        | ControlMsg::TunnelClose { .. }) => {
                            tunnel_mgr.handle_message(msg);
                        }
                        other => {
                            if let Err(e) = injector.apply_control(&other) {
                                warn!(error = %e, "input injection error");
                                let immediate = matches!(
                                    other,
                                    ControlMsg::SendCtrlAltDel | ControlMsg::SendKeyCombo { .. }
                                );
                                let should_notify = immediate
                                    || last_input_notice_at.is_none_or(|t| {
                                        t.elapsed() >= Duration::from_secs(8)
                                    });
                                if should_notify {
                                    last_input_notice_at = Some(Instant::now());
                                    let _ = ctrl_tx
                                        .send(&WireFrame::Control(ControlMsg::HostNotice {
                                            message: e.to_string(),
                                        }))
                                        .await;
                                }
                            }
                        }
                    },
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
                }
            }
        }
    }

    stop_flag.store(true, Ordering::Release);
    term_mgr.close_all();
    ctrl_tx.close().await;
    video_send_task.abort();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = capture_thread.join();
    })
    .await;

    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
