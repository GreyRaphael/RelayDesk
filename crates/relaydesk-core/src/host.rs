use crate::capture::{CursorUpdate, ScreenCapturer};
use crate::now_ms;
use crate::clipboard::{ClipboardChange, ClipboardWorker};
use crate::codec::{
    EncoderConfig, VideoCodec, VideoCodecPreference, create_encoder_for,
    host_preferred_video_codec, negotiate_video_codec, supports_hw_h265_encoder,
};
use crate::file_transfer::{FileTransferEngine, TransferEvent, next_clipboard_batch_id};
use crate::input::InputInjector;
use crate::platform::privacy::PrivacyBlackoutGuard;
use crate::terminal::HostTerminalManager;
use crate::transport::{
    DualSessionTransport, FrameSender,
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
use std::time::{Duration, Instant};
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
    pub video_codec_preference: VideoCodecPreference,
    pub enable_lan_discovery: bool,
    /// Report local LAN IPs to the relay server so same-LAN viewers auto-upgrade to direct TCP.
    pub advertise_lan: bool,
    /// Black out local physical monitor(s) while at least one viewer session is active.
    pub privacy_blackout: bool,
}

impl HostConfig {
    /// True when transitioning from `self` to `next` requires restarting listeners or the
    /// relay WebSocket registration (as opposed to live in-place hot update).
    fn requires_restart(&self, next: &Self) -> bool {
        let relay_active = self.server.is_some() && self.auth_token.is_some();
        self.device_id != next.device_id
            || self.server != next.server
            || self.auth_token != next.auth_token
            || self.direct_port != next.direct_port
            || self.encoder_cfg != next.encoder_cfg
            || self.video_codec_preference != next.video_codec_preference
            || self.enable_lan_discovery != next.enable_lan_discovery
            || self.advertise_lan != next.advertise_lan
            || (relay_active && self.device_name != next.device_name)
    }
}

/// Reference-counted RAII coordinator ensuring privacy blackout activates when the first
/// viewer connects (or when toggled on mid-session) and restores the physical screen when
/// the last viewer leaves or privacy blackout is disabled — without blocking Tokio workers.
struct PrivacyCoordinator {
    enabled: AtomicBool,
    state: Mutex<(usize, Option<PrivacyBlackoutGuard>)>,
}

impl PrivacyCoordinator {
    fn new(enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            enabled: AtomicBool::new(enabled),
            state: Mutex::new((0, None)),
        })
    }

    async fn acquire(self: &Arc<Self>) -> (SessionPrivacyGuard, Option<String>) {
        let should_activate = {
            let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            g.0 += 1;
            self.enabled.load(Ordering::Acquire) && g.1.is_none()
        };
        let mut failure_notice = None;
        if should_activate
            && let Ok(guard) = tokio::task::spawn_blocking(PrivacyBlackoutGuard::activate).await
        {
            if let Some(reason) = guard.failure_reason() {
                failure_notice = Some(format!(
                    "防偷窥黑屏未生效 / Privacy blackout inactive: {reason}"
                ));
            }
            let extra = {
                let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if self.enabled.load(Ordering::Acquire) && g.0 > 0 && g.1.is_none() {
                    g.1 = Some(guard);
                    None
                } else {
                    Some(guard)
                }
            };
            if let Some(extra) = extra {
                let _ = tokio::task::spawn_blocking(move || drop(extra)).await;
            }
        }
        (
            SessionPrivacyGuard {
                coord: Arc::clone(self),
            },
            failure_notice,
        )
    }

    async fn set_enabled(self: &Arc<Self>, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
        if !enabled {
            let old = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .1
                .take();
            if let Some(guard) = old {
                let _ = tokio::task::spawn_blocking(move || drop(guard)).await;
            }
            return;
        }
        let need_activate = {
            let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
            g.0 > 0 && g.1.is_none()
        };
        if need_activate
            && let Ok(guard) = tokio::task::spawn_blocking(PrivacyBlackoutGuard::activate).await
        {
            let extra = {
                let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if self.enabled.load(Ordering::Acquire) && g.0 > 0 && g.1.is_none() {
                    g.1 = Some(guard);
                    None
                } else {
                    Some(guard)
                }
            };
            if let Some(extra) = extra {
                let _ = tokio::task::spawn_blocking(move || drop(extra)).await;
            }
        }
    }
}

struct SessionPrivacyGuard {
    coord: Arc<PrivacyCoordinator>,
}

impl Drop for SessionPrivacyGuard {
    fn drop(&mut self) {
        let dropped = {
            let mut g = self.coord.state.lock().unwrap_or_else(|e| e.into_inner());
            g.0 = g.0.saturating_sub(1);
            if g.0 == 0 { g.1.take() } else { None }
        };
        if let Some(guard) = dropped {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn_blocking(move || drop(guard));
            } else {
                drop(guard);
            }
        }
    }
}

pub use crate::HostStatus;

/// Factory creating OS capture + input handles on demand when a viewer connects.
pub trait HostBackendFactory: Send + Sync + 'static {
    fn create_session_io(&self) -> Result<(Box<dyn ScreenCapturer>, Box<dyn InputInjector>)>;
}

static ACTIVE_HOST_ENGINES: AtomicUsize = AtomicUsize::new(0);

/// Running host engine handle; dropping or calling `stop()` cleanly shuts down background tasks.
pub struct HostEngine {
    live_cfg: HostConfig,
    device_name: Arc<Mutex<String>>,
    privacy_coord: Arc<PrivacyCoordinator>,
    direct_port: u16,
    direct_listener: DirectTcpListener,
    discovery: Option<crate::transport::lan::LanDiscoveryHandle>,
    shutdown_tx: watch::Sender<bool>,
    relay_connected: Arc<AtomicBool>,
    active_sessions: Arc<AtomicUsize>,
    hw_cache_released: AtomicBool,
}

impl HostEngine {
    pub async fn start(cfg: HostConfig, backend: Arc<dyn HostBackendFactory>) -> Result<Self> {
        let (direct_listener, mut standalone_direct_rx) =
            DirectTcpListener::bind(cfg.direct_port, cfg.direct_token.clone()).await?;
        let actual_port = direct_listener.port();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let relay_connected = Arc::new(AtomicBool::new(false));
        let active_sessions = Arc::new(AtomicUsize::new(0));
        let privacy_coord = PrivacyCoordinator::new(cfg.privacy_blackout);
        let device_name = Arc::new(Mutex::new(cfg.device_name.clone()));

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
            let cfg_vcodec = cfg.video_codec_preference;
            let host_name = Arc::clone(&device_name);
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = sd.changed() => break,
                        maybe_transport = standalone_direct_rx.recv() => {
                            let Some(transport) = maybe_transport else { break };
                            let b = Arc::clone(&backend_lan);
                            let sc = Arc::clone(&sessions_cnt);
                            let pc = Arc::clone(&privacy_lan);
                            let hn = host_name
                                .lock()
                                .map(|s| s.clone())
                                .unwrap_or_else(|e| e.into_inner().clone());
                            let sess_sd = sd.clone();
                            tokio::spawn(async move {
                                sc.fetch_add(1, Ordering::Relaxed);
                                let (_privacy_guard, privacy_notice) = pc.acquire().await;
                                if let Err(e) = run_host_session_with_shutdown(
                                    transport,
                                    b,
                                    None,
                                    cfg_enc,
                                    cfg_vcodec,
                                    None,
                                    &hn,
                                    privacy_notice,
                                    sess_sd.clone(),
                                )
                                .await
                                {
                                    warn!(error = %e, "LAN direct host session ended with error");
                                }
                                sc.fetch_sub(1, Ordering::Relaxed);
                                if !*sess_sd.borrow() {
                                    spawn_replenish_host_hw_caches(cfg_enc.preference, cfg_vcodec);
                                }
                            });
                        }
                    }
                }
            });
        }

        // Relay agent registration & invite loop (when server + token are configured)
        if let (Some(endpoint), Some(auth_token)) = (cfg.server.clone(), cfg.auth_token.clone()) {
            let ctx = AgentLoopCtx {
                cfg: cfg.clone(),
                endpoint,
                auth_token,
                actual_port,
                direct_listener: direct_listener.clone(),
                backend: Arc::clone(&backend),
                relay_connected: Arc::clone(&relay_connected),
                active_sessions: Arc::clone(&active_sessions),
                privacy_coord: Arc::clone(&privacy_coord),
                shutdown: shutdown_rx.clone(),
            };
            tokio::spawn(run_agent_loop(ctx));
        }

        ACTIVE_HOST_ENGINES.fetch_add(1, Ordering::AcqRel);
        let prewarm_pref = cfg.encoder_cfg.preference;
        let prewarm_vcodec = cfg.video_codec_preference;
        tokio::task::spawn_blocking(move || {
            #[cfg(target_os = "windows")]
            {
                crate::platform::windows::enable_per_monitor_dpi_awareness();
                crate::platform::windows::prewarm_dxgi_capture_cache();
            }
            crate::codec::prewarm_host_hw_cache(prewarm_pref, prewarm_vcodec);
        });

        Ok(Self {
            live_cfg: cfg,
            device_name,
            privacy_coord,
            direct_port: actual_port,
            direct_listener,
            discovery,
            shutdown_tx,
            relay_connected,
            active_sessions,
            hw_cache_released: AtomicBool::new(false),
        })
    }

    /// Apply lightweight config updates (`direct_token`, `privacy_blackout`, and LAN-only
    /// `device_name`) in place without restarting listeners or dropping active sessions.
    /// Returns `false` when a full restart is required (e.g. port, server, auth, or codec changed).
    pub async fn try_update_live_config(&mut self, next: &HostConfig) -> bool {
        if *self.shutdown_tx.borrow() || self.live_cfg.requires_restart(next) {
            return false;
        }
        self.direct_listener
            .set_static_token(next.direct_token.clone())
            .await;
        if let Ok(mut name_slot) = self.device_name.lock() {
            *name_slot = next.device_name.clone();
        }
        if let Some(d) = &self.discovery {
            let pin_configured = next.direct_token.as_deref().is_some_and(|t| !t.is_empty());
            d.update_meta(next.device_name.clone(), pin_configured)
                .await;
        }
        self.privacy_coord.set_enabled(next.privacy_blackout).await;
        self.live_cfg = next.clone();
        true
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

    fn release_hw_cache_once(&self) {
        if !self.hw_cache_released.swap(true, Ordering::AcqRel)
            && ACTIVE_HOST_ENGINES.fetch_sub(1, Ordering::AcqRel) == 1
        {
            crate::codec::clear_host_hw_cache();
            #[cfg(target_os = "windows")]
            crate::platform::windows::clear_dxgi_capture_cache();
        }
    }

    pub fn stop(&self) {
        let _ = self.shutdown_tx.send(true);
        self.direct_listener.shutdown();
        if let Some(d) = &self.discovery {
            d.abort();
        }
        self.release_hw_cache_once();
    }

    /// Stop the engine and wait until both TCP direct and UDP discovery sockets have closed.
    pub async fn stop_and_wait(&self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(d) = &self.discovery {
            tokio::join!(self.direct_listener.shutdown_and_wait(), d.shutdown_and_wait());
        } else {
            self.direct_listener.shutdown_and_wait().await;
        }
        self.release_hw_cache_once();
    }
}

impl Drop for HostEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

/// In-process host runtime running [`HostEngine`] on a provided Tokio runtime handle.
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

    pub fn start(&mut self, cfg: HostConfig) -> Result<()> {
        if let Some(engine) = self.engine.as_mut()
            && self.rt.block_on(engine.try_update_live_config(&cfg))
        {
            return Ok(());
        }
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

    pub fn stop(&mut self) {
        if let Some(engine) = self.engine.take() {
            self.rt.block_on(engine.stop_and_wait());
        }
    }

    pub fn status(&self) -> HostStatus {
        self.engine
            .as_ref()
            .map(HostEngine::status)
            .unwrap_or(HostStatus::Stopped)
    }
}

struct AgentLoopCtx {
    cfg: HostConfig,
    endpoint: ServerEndpoint,
    auth_token: String,
    actual_port: u16,
    direct_listener: DirectTcpListener,
    backend: Arc<dyn HostBackendFactory>,
    relay_connected: Arc<AtomicBool>,
    active_sessions: Arc<AtomicUsize>,
    privacy_coord: Arc<PrivacyCoordinator>,
    shutdown: watch::Receiver<bool>,
}

struct InvitedSession {
    endpoint: ServerEndpoint,
    direct_listener: DirectTcpListener,
    session_id: String,
    session_token: String,
    viewer_codecs: Vec<VideoCodec>,
    backend: Arc<dyn HostBackendFactory>,
    enc_cfg: EncoderConfig,
    video_codec_pref: VideoCodecPreference,
    hostname: String,
    privacy_notice: Option<String>,
    shutdown: watch::Receiver<bool>,
}

impl AgentLoopCtx {
    fn spawn_invited_session(
        &self,
        session_id: String,
        session_token: String,
        viewer_codecs: Vec<VideoCodec>,
    ) {
        let sc = Arc::clone(&self.active_sessions);
        let pc = Arc::clone(&self.privacy_coord);
        let endpoint = self.endpoint.clone();
        let direct_listener = self.direct_listener.clone();
        let backend = Arc::clone(&self.backend);
        let enc_cfg = self.cfg.encoder_cfg;
        let video_codec_pref = self.cfg.video_codec_preference;
        let hostname = self.cfg.device_name.clone();
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            sc.fetch_add(1, Ordering::Relaxed);
            let (_privacy_guard, privacy_notice) = pc.acquire().await;
            let invite = InvitedSession {
                endpoint,
                direct_listener,
                session_id,
                session_token,
                viewer_codecs,
                backend,
                enc_cfg,
                video_codec_pref,
                hostname,
                privacy_notice,
                shutdown: shutdown.clone(),
            };
            if let Err(e) = accept_invited_session(invite).await {
                warn!(error = %e, "invited session ended");
            }
            sc.fetch_sub(1, Ordering::Relaxed);
            if !*shutdown.borrow() {
                spawn_replenish_host_hw_caches(enc_cfg.preference, video_codec_pref);
            }
        });
    }
}

fn spawn_replenish_host_hw_caches(
    pref: crate::codec::CodecPreference,
    video_pref: VideoCodecPreference,
) {
    tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "windows")]
        crate::platform::windows::replenish_dxgi_capture_cache();
        crate::codec::replenish_host_hw_cache(pref, video_pref);
    });
}

async fn run_agent_loop(mut ctx: AgentLoopCtx) {
    let mut backoff = Duration::from_secs(1);

    loop {
        if *ctx.shutdown.borrow() {
            break;
        }
        match connect_ws_endpoint(&ctx.endpoint, "/ws/agent", Some(&ctx.auth_token)).await {
            Ok(mut ws) => {
                backoff = Duration::from_secs(1);
                let register = AgentToServer::Register {
                    device_id: ctx.cfg.device_id.clone(),
                    name: ctx.cfg.device_name.clone(),
                    os: std::env::consts::OS.to_string(),
                    lan_addrs: if ctx.cfg.advertise_lan {
                        local_lan_ipv4s()
                    } else {
                        Vec::new()
                    },
                    direct_port: ctx.cfg.advertise_lan.then_some(ctx.actual_port),
                };
                if let Ok(text) = serde_json::to_string(&register) {
                    if ws.send(Message::Text(text.into())).await.is_err() {
                        continue;
                    }
                    let _ = ws.flush().await;
                }
                ctx.relay_connected.store(true, Ordering::Relaxed);
                info!(device = %ctx.cfg.device_name, "host connected to relay");

                let mut hb = tokio::time::interval(HEARTBEAT_INTERVAL);
                hb.tick().await;
                let mut inflight_pings: usize = 0;

                loop {
                    tokio::select! {
                        _ = ctx.shutdown.changed() => {
                            let _ = ws.close(None).await;
                            ctx.relay_connected.store(false, Ordering::Relaxed);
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
                                            viewer_codecs,
                                        }) => {
                                            info!(
                                                %session_id,
                                                %viewer_name,
                                                ?viewer_codecs,
                                                "received session invite"
                                            );
                                            ctx.spawn_invited_session(
                                                session_id,
                                                session_token,
                                                viewer_codecs,
                                            );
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
                ctx.relay_connected.store(false, Ordering::Relaxed);
            }
            Err(e) => {
                warn!(error = %e, retry_secs = backoff.as_secs(), "failed to connect to relay");
            }
        }

        tokio::select! {
            _ = ctx.shutdown.changed() => break,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

type PrewarmedCapturePayload = (Box<dyn ScreenCapturer>, InitialDisplaySnapshot);

struct PrewarmedIoMeta {
    injector: Box<dyn InputInjector>,
    init_dims: (u32, u32),
}

struct CaptureStartParams {
    ctrl: Arc<CaptureControl>,
    target_codec: VideoCodec,
    video_tx: mpsc::Sender<WireFrame>,
    cap_ctrl_tx: mpsc::Sender<ControlMsg>,
}

#[inline]
fn codec_to_u8(codec: VideoCodec) -> u8 {
    match codec {
        VideoCodec::H264 => 0,
        VideoCodec::H265 => 1,
    }
}

#[inline]
fn codec_from_u8(v: u8) -> VideoCodec {
    match v {
        1 => VideoCodec::H265,
        _ => VideoCodec::H264,
    }
}

/// Pre-warms BOTH the OS capture/input backend (`create_session_io`) and the video encoder
/// (`create_encoder_for` + `prewarm(w, h)`) in parallel with session network handshakes, keeping
/// COM/GPU encoder handles pinned to the dedicated capture/encode OS thread.
struct PrewarmedSession {
    io_meta_task: tokio::task::JoinHandle<Result<PrewarmedIoMeta>>,
    start_tx: Option<std::sync::mpsc::SyncSender<CaptureStartParams>>,
    worker_thread: Option<std::thread::JoinHandle<()>>,
    preencoded_idr_ready: Arc<AtomicBool>,
    prewarmed_codec: Arc<AtomicU8>,
}

/// Cap the pre-encoded initial IDR bitrate so fresh WSS relay connections avoid 300-450 KB
/// first-frame bursts during TCP slow start; steady-state quality ramps immediately after frame #1.
const INITIAL_IDR_MAX_BPS: u32 = 1_500_000;

struct PrewarmedInitialFrame {
    cached_frame: Option<crate::codec::BgraFrame>,
    initial_idr: Option<crate::codec::EncodedPacket>,
}

/// Capture and encode the first IDR keyframe during the WSS/LAN handshake window so the host
/// emits frame #1 immediately on `PrewarmedSession::attach` instead of paying capture + encode
/// latency serially after `SessionHello`.
fn preencode_initial_idr(
    capturer: &mut Box<dyn ScreenCapturer>,
    encoder: &mut Box<dyn crate::codec::VideoEncoder>,
    backend_kind: &mut crate::codec::CodecBackend,
    effective_enc_cfg: EncoderConfig,
) -> PrewarmedInitialFrame {
    let cap_started = Instant::now();
    let mut cached_frame = None;
    for attempt in 0..2 {
        match capturer.capture_frame() {
            Ok(Some(bgra)) => {
                cached_frame = Some(bgra);
                break;
            }
            Ok(None) if attempt == 0 => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(None) => break,
            Err(e) => {
                debug!(error = %e, "prewarm initial capture skipped; will retry in main loop");
                break;
            }
        }
    }
    let capture_ms = cap_started.elapsed().as_millis() as u64;

    let Some(ref bgra) = cached_frame else {
        debug!(capture_ms, "prewarm initial capture returned no frame");
        return PrewarmedInitialFrame {
            cached_frame: None,
            initial_idr: None,
        };
    };

    let enc_started = Instant::now();
    let mut repeat_passes: u8 = 0;
    let mut encode_res = encoder.encode(bgra, true);
    if let Err(ref e) = encode_res
        && effective_enc_cfg.preference == crate::codec::CodecPreference::Auto
        && *backend_kind != crate::codec::CodecBackend::OpenH264
    {
        warn!(
            encoder = backend_kind.label(),
            error = %e,
            "hardware H.264 encoder failed during prewarm IDR; falling back to OpenH264"
        );
        *encoder = Box::new(crate::codec::OpenH264Encoder::new(effective_enc_cfg));
        *backend_kind = crate::codec::CodecBackend::OpenH264;
        encode_res = encoder.encode(bgra, true);
    }

    let mut initial_idr = match encode_res {
        Ok(Some(pkt)) => Some(pkt),
        Ok(None) => {
            // Async hardware MFTs may buffer the initial IDR until 1–3 repeat frames are fed.
            let mut pkt_out = None;
            for _ in 0..4 {
                repeat_passes = repeat_passes.saturating_add(1);
                std::thread::sleep(Duration::from_millis(2));
                match encoder.encode_repeat(bgra) {
                    Ok(Some(pkt)) => {
                        pkt_out = Some(pkt);
                        break;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        debug!(error = %e, "prewarm async IDR prime stopped");
                        break;
                    }
                }
            }
            pkt_out
        }
        Err(e) => {
            debug!(error = %e, "prewarm initial IDR encode deferred to main loop");
            None
        }
    };
    let encode_ms = enc_started.elapsed().as_millis() as u64;

    if let Some(ref pkt) = initial_idr {
        debug!(
            codec = pkt.codec.label(),
            bytes = pkt.data.len(),
            width = pkt.width,
            height = pkt.height,
            keyframe = pkt.keyframe,
            capture_ms,
            encode_ms,
            repeat_passes,
            startup_bps = effective_enc_cfg.bitrate_bps,
            "pre-encoded initial video IDR frame during handshake window"
        );
        if !pkt.keyframe {
            initial_idr = None;
        }
    } else {
        debug!(
            capture_ms,
            encode_ms,
            repeat_passes,
            "prewarm initial IDR did not emit packet; deferring to main loop"
        );
    }

    PrewarmedInitialFrame {
        cached_frame,
        initial_idr,
    }
}

impl PrewarmedSession {
    fn spawn(
        backend: Arc<dyn HostBackendFactory>,
        enc_cfg: EncoderConfig,
        prewarm_codec: VideoCodec,
    ) -> Self {
        let (cap_tx, cap_rx) = std::sync::mpsc::sync_channel::<PrewarmedCapturePayload>(1);
        let (start_tx, start_rx) = std::sync::mpsc::sync_channel::<CaptureStartParams>(1);
        let preencoded_idr_ready = Arc::new(AtomicBool::new(false));
        let preencoded_idr_ready_worker = Arc::clone(&preencoded_idr_ready);
        let prewarmed_codec = Arc::new(AtomicU8::new(codec_to_u8(prewarm_codec)));
        let prewarmed_codec_worker = Arc::clone(&prewarmed_codec);

        let worker_thread = std::thread::spawn(move || {
            let mut effective_enc_cfg = enc_cfg;
            let mut startup_enc_cfg = effective_enc_cfg;
            startup_enc_cfg.bitrate_bps = startup_enc_cfg.bitrate_bps.min(INITIAL_IDR_MAX_BPS);
            let (mut encoder, mut backend_kind) = match create_encoder_for(prewarm_codec, startup_enc_cfg) {
                Ok(pair) => pair,
                Err(e) => {
                    warn!(error = %e, "failed to initialize requested video encoder; falling back to OpenH264");
                    (
                        Box::new(crate::codec::OpenH264Encoder::new(startup_enc_cfg))
                            as Box<dyn crate::codec::VideoEncoder>,
                        crate::codec::CodecBackend::OpenH264,
                    )
                }
            };
            prewarmed_codec_worker.store(codec_to_u8(encoder.codec()), Ordering::Release);
            info!(
                encoder = backend_kind.label(),
                codec = encoder.codec().label(),
                "host video encoder started"
            );

            let Ok((mut capturer, init)) = cap_rx.recv() else {
                return;
            };

            // When the OS capturer already filters idle frames (Windows DXGI `LastPresentTime`),
            // skip the encoder's redundant 8–33 MB full-frame memcmp + memcpy on every frame.
            let reports_idle = capturer.reports_idle_frames();
            if reports_idle {
                effective_enc_cfg.skip_identical_frames = false;
                startup_enc_cfg.skip_identical_frames = false;
                encoder.set_skip_identical_frames(false);
            }

            if let Err(e) = encoder.prewarm(init.dims.0, init.dims.1) {
                if effective_enc_cfg.preference == crate::codec::CodecPreference::Auto
                    && backend_kind != crate::codec::CodecBackend::OpenH264
                {
                    warn!(
                        encoder = backend_kind.label(),
                        codec = encoder.codec().label(),
                        error = %e,
                        "hardware video encoder prewarm failed; falling back to OpenH264"
                    );
                    encoder = Box::new(crate::codec::OpenH264Encoder::new(startup_enc_cfg));
                    backend_kind = crate::codec::CodecBackend::OpenH264;
                    prewarmed_codec_worker.store(codec_to_u8(encoder.codec()), Ordering::Release);
                    let _ = encoder.prewarm(init.dims.0, init.dims.1);
                } else {
                    warn!(
                        encoder = backend_kind.label(),
                        error = %e,
                        "video encoder prewarm failed; will retry on first frame"
                    );
                }
            }

            let mut preencoded = preencode_initial_idr(
                &mut capturer,
                &mut encoder,
                &mut backend_kind,
                startup_enc_cfg,
            );
            prewarmed_codec_worker.store(codec_to_u8(encoder.codec()), Ordering::Release);
            if preencoded.initial_idr.is_some() {
                preencoded_idr_ready_worker.store(true, Ordering::Release);
            }

            let Ok(start) = start_rx.recv() else {
                return;
            };

            if encoder.codec() != start.target_codec {
                debug!(
                    prewarmed = encoder.codec().label(),
                    negotiated = start.target_codec.label(),
                    "reconfiguring host encoder to match negotiated viewer codec"
                );
                preencoded.initial_idr = None;
                preencoded_idr_ready_worker.store(false, Ordering::Release);
                if let Ok((mut switched, switched_backend)) =
                    create_encoder_for(start.target_codec, startup_enc_cfg)
                {
                    if reports_idle {
                        switched.set_skip_identical_frames(false);
                    }
                    let _ = switched.prewarm(init.dims.0, init.dims.1);
                    encoder = switched;
                    backend_kind = switched_backend;
                }
            }

            run_capture_encode_loop(
                capturer,
                encoder,
                backend_kind,
                effective_enc_cfg,
                startup_enc_cfg.bitrate_bps,
                reports_idle,
                init,
                preencoded,
                start.ctrl,
                start.video_tx,
                start.cap_ctrl_tx,
            );
        });

        let io_meta_task = tokio::task::spawn_blocking(move || {
            let (capturer, injector) = backend.create_session_io()?;
            let init_dims = capturer.dimensions();
            let init_headless = capturer.is_headless();
            // Defer `available_resolutions()` (`EnumDisplaySettingsW` loop on Windows) until
            // right after frame #0 IDR is sent so initial capture starts ~25-33 ms sooner.
            let init_display_count = capturer.displays().len();
            let snapshot = InitialDisplaySnapshot {
                dims: init_dims,
                is_headless: init_headless,
                display_count: init_display_count,
            };
            cap_tx
                .send((capturer, snapshot))
                .map_err(|_| anyhow::anyhow!("capture/encode worker exited before prewarm handoff"))?;
            Ok(PrewarmedIoMeta {
                injector,
                init_dims,
            })
        });

        Self {
            io_meta_task,
            start_tx: Some(start_tx),
            worker_thread: Some(worker_thread),
            preencoded_idr_ready,
            prewarmed_codec,
        }
    }

    fn preencoded_idr_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.preencoded_idr_ready)
    }

    fn prewarmed_codec(&self) -> VideoCodec {
        codec_from_u8(self.prewarmed_codec.load(Ordering::Acquire))
    }

    async fn await_io_meta(&mut self) -> Result<PrewarmedIoMeta> {
        (&mut self.io_meta_task)
            .await
            .map_err(|e| anyhow::anyhow!("host backend init task failed: {e}"))?
    }

    fn attach(
        mut self,
        ctrl: Arc<CaptureControl>,
        target_codec: VideoCodec,
        video_tx: mpsc::Sender<WireFrame>,
        cap_ctrl_tx: mpsc::Sender<ControlMsg>,
    ) -> Result<std::thread::JoinHandle<()>> {
        let start_tx = self
            .start_tx
            .take()
            .ok_or_else(|| anyhow::anyhow!("prewarmed session already attached"))?;
        let worker = self
            .worker_thread
            .take()
            .ok_or_else(|| anyhow::anyhow!("prewarmed worker thread missing"))?;
        start_tx
            .send(CaptureStartParams {
                ctrl,
                target_codec,
                video_tx,
                cap_ctrl_tx,
            })
            .map_err(|_| anyhow::anyhow!("prewarmed capture/encode worker exited early"))?;
        Ok(worker)
    }
}

impl Drop for PrewarmedSession {
    fn drop(&mut self) {
        // Dropping `start_tx` wakes the prewarmed worker thread so it drops capturer & encoder
        // cleanly without blocking a Tokio worker thread.
        drop(self.start_tx.take());
    }
}

/// Race LAN direct upgrade vs WSS relay so LAN traffic stays off the VPS while
/// off-LAN viewers connect over WSS without any extra round-trip.
/// Pre-warms both the capture/input backend and the H.264 encoder in parallel with
/// network handshakes so DXGI and Media Foundation setup are hidden behind pairing RTT.
async fn accept_invited_session(invite: InvitedSession) -> Result<()> {
    // Select prewarm codec immediately at `t = 0`: when the relay server forwarded `viewer_codecs`,
    // use exact negotiation; on older servers (empty `viewer_codecs`), prewarm the host's preferred
    // codec and re-verify once `SessionHello` arrives.
    let prewarm_codec = if !invite.viewer_codecs.is_empty() {
        negotiate_video_codec(
            &invite.viewer_codecs,
            invite.enc_cfg.preference,
            invite.video_codec_pref,
            supports_hw_h265_encoder(),
        )
    } else {
        host_preferred_video_codec(invite.enc_cfg.preference, invite.video_codec_pref)
    };
    let prewarm = PrewarmedSession::spawn(Arc::clone(&invite.backend), invite.enc_cfg, prewarm_codec);

    let lan_rx = invite
        .direct_listener
        .register_invite_token(invite.session_token.clone())
        .await;

    let mut relay_transport = connect_relay_session(
        &invite.endpoint,
        &invite.session_id,
        &invite.session_token,
        "host",
    )
    .await?;

    // Wait for either a LAN direct viewer OR the first control message arriving on the relay channel.
    let (chosen, viewer_codecs_hello): (DualSessionTransport, Option<Vec<VideoCodec>>) = tokio::select! {
        lan_res = lan_rx => {
            if let Ok(lan_t) = lan_res {
                info!(session_id = %invite.session_id, "session upgraded to LAN direct");
                let fallback_codecs = (!invite.viewer_codecs.is_empty()).then_some(invite.viewer_codecs);
                (lan_t, fallback_codecs)
            } else {
                (relay_transport, None)
            }
        }
        first_ctrl = tokio::time::timeout(Duration::from_secs(15), relay_transport.ctrl.rx.recv()) => {
            invite.direct_listener.remove_invite_token(&invite.session_token).await;
            match first_ctrl {
                Ok(Ok(Some(WireFrame::Control(ControlMsg::SessionHello {
                    protocol_version,
                    supported_codecs,
                    ..
                })))) => {
                    if protocol_version != PROTOCOL_VERSION {
                        let msg = format!(
                            "protocol version mismatch (viewer v{protocol_version}, host v{PROTOCOL_VERSION}); please upgrade RelayDesk on both sides"
                        );
                        warn!(
                            session_id = %invite.session_id,
                            viewer_version = protocol_version,
                            host_version = PROTOCOL_VERSION,
                            "rejecting relay session due to protocol version mismatch"
                        );
                        let _ = relay_transport
                            .ctrl
                            .tx
                            .send(&WireFrame::Control(ControlMsg::SessionHello {
                                protocol_version: PROTOCOL_VERSION,
                                width: 0,
                                height: 0,
                                hostname: invite.hostname.clone(),
                                os: std::env::consts::OS.to_string(),
                                supported_codecs: Vec::new(),
                            }))
                            .await;
                        let _ = relay_transport
                            .ctrl
                            .tx
                            .send(&WireFrame::Control(ControlMsg::HostNotice {
                                message: msg.clone(),
                            }))
                            .await;
                        relay_transport.ctrl.tx.close().await;
                        anyhow::bail!("{msg}");
                    }
                    info!(session_id = %invite.session_id, "session running over WSS relay");
                    (relay_transport, Some(supported_codecs))
                }
                Ok(Ok(Some(_other))) => {
                    let msg = format!(
                        "protocol version mismatch: viewer did not send SessionHello v{PROTOCOL_VERSION}; please upgrade RelayDesk on both sides"
                    );
                    warn!(
                        session_id = %invite.session_id,
                        host_version = PROTOCOL_VERSION,
                        "rejecting relay session without valid SessionHello"
                    );
                    let _ = relay_transport
                        .ctrl
                        .tx
                        .send(&WireFrame::Control(ControlMsg::HostNotice {
                            message: msg.clone(),
                        }))
                        .await;
                    relay_transport.ctrl.tx.close().await;
                    anyhow::bail!("{msg}");
                }
                Ok(Err(e)) => {
                    anyhow::bail!(
                        "viewer handshake decode failed (possible protocol version mismatch): {e}"
                    );
                }
                _ => {
                    anyhow::bail!("viewer never completed session handshake");
                }
            }
        }
    };

    run_host_session_with_shutdown(
        chosen,
        invite.backend,
        Some(prewarm),
        invite.enc_cfg,
        invite.video_codec_pref,
        viewer_codecs_hello,
        &invite.hostname,
        invite.privacy_notice,
        invite.shutdown,
    )
    .await
}

fn build_display_list(capturer: &dyn ScreenCapturer) -> ControlMsg {
    ControlMsg::DisplayList {
        displays: capturer.displays(),
        active_index: capturer.active_display_index(),
        modes: capturer.available_resolutions(),
        is_headless: capturer.is_headless(),
    }
}

/// Shared lock-free/low-contention control plane between the async host control loop and the
/// blocking capture/encode OS thread (replaces seven separate `Arc<Atomic*>` / `Arc<Mutex<...>>`).
struct CaptureControl {
    force_idr: AtomicBool,
    preencoded_idr_ready: Arc<AtomicBool>,
    startup_keyframe_seen: AtomicBool,
    last_idr_at: Mutex<Option<Instant>>,
    target_bitrate: AtomicU32,
    target_fps: AtomicU8,
    pending_display: AtomicI32,
    pending_resolution: Mutex<Option<(u32, u32)>>,
    pending_codec: Mutex<Option<VideoCodec>>,
    /// Worst recent video-channel TCP/WSS write latency (`>= VIDEO_SEND_STALL_THRESHOLD_MS`)
    /// observed by the async video TX task; drained by the capture loop to step down bitrate
    /// before `video_tx` overflows even when Ctrl-channel RTT still looks low.
    video_send_stall_ms: AtomicU32,
    stream_paused: AtomicBool,
    stop: AtomicBool,
}

impl CaptureControl {
    /// Minimum interval between peer-requested IDR keyframes so a bursty viewer queue cannot
    /// lock a hardware encoder (e.g. 420 KB IDRs) into an infinite 1 fps keyframe storm.
    const PEER_IDR_COOLDOWN: Duration = Duration::from_millis(1500);
    /// Single-frame socket write latency threshold that signals video-channel TCP backpressure.
    const VIDEO_SEND_STALL_THRESHOLD_MS: u32 = 150;

    fn new(enc_cfg: EncoderConfig, preencoded_idr_ready: Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            force_idr: AtomicBool::new(true),
            preencoded_idr_ready,
            startup_keyframe_seen: AtomicBool::new(false),
            last_idr_at: Mutex::new(None),
            target_bitrate: AtomicU32::new(enc_cfg.bitrate_bps),
            target_fps: AtomicU8::new((enc_cfg.max_fps.round() as u8).clamp(5, 120)),
            pending_display: AtomicI32::new(-1),
            pending_resolution: Mutex::new(None),
            pending_codec: Mutex::new(None),
            video_send_stall_ms: AtomicU32::new(0),
            stream_paused: AtomicBool::new(false),
            stop: AtomicBool::new(false),
        })
    }

    fn record_video_send_ms(&self, send_ms: u32) {
        if send_ms >= Self::VIDEO_SEND_STALL_THRESHOLD_MS {
            self.video_send_stall_ms
                .fetch_max(send_ms, Ordering::Relaxed);
        }
    }

    fn take_video_send_stall_ms(&self) -> u32 {
        self.video_send_stall_ms.swap(0, Ordering::AcqRel)
    }

    fn request_keyframe(&self) {
        self.force_idr.store(true, Ordering::Release);
    }

    fn mark_idr_emitted(&self, now: Instant) {
        if let Ok(mut guard) = self.last_idr_at.lock() {
            *guard = Some(now);
        }
    }

    /// Deduplicate the viewer's initial pipelined `RequestKeyframe` sent immediately behind
    /// `SessionHello` when the host already pre-encoded an initial IDR, and enforce a cooldown
    /// against repeated peer IDR requests without affecting local display/resolution switches.
    fn request_keyframe_from_peer(&self) {
        let _ = self.request_keyframe_from_peer_at(Instant::now());
    }

    fn request_keyframe_from_peer_at(&self, now: Instant) -> bool {
        if !self.startup_keyframe_seen.swap(true, Ordering::AcqRel)
            && self.preencoded_idr_ready.load(Ordering::Acquire)
        {
            return false;
        }
        if let Ok(mut guard) = self.last_idr_at.lock() {
            if guard.is_some_and(|t| now.saturating_duration_since(t) < Self::PEER_IDR_COOLDOWN) {
                return false;
            }
            *guard = Some(now);
        }
        self.request_keyframe();
        true
    }

    fn set_paused(&self, paused: bool) {
        self.stream_paused.store(paused, Ordering::Release);
        if !paused {
            self.request_keyframe();
        }
    }

    fn select_display(&self, index: u32) {
        self.pending_display.store(index as i32, Ordering::Release);
    }

    fn request_resolution(&self, width: u32, height: u32) {
        if let Ok(mut slot) = self.pending_resolution.lock() {
            *slot = Some((width, height));
        }
    }

    fn request_codec_switch(&self, codec: VideoCodec) {
        if let Ok(mut slot) = self.pending_codec.lock() {
            *slot = Some(codec);
        }
    }

    fn take_pending_codec(&self) -> Option<VideoCodec> {
        self.pending_codec.lock().ok().and_then(|mut slot| slot.take())
    }

    fn set_quality(&self, bitrate_bps: u32, max_fps: u8) {
        self.target_bitrate
            .store(bitrate_bps.clamp(250_000, 20_000_000), Ordering::Relaxed);
        if max_fps > 0 {
            self.target_fps
                .store(max_fps.clamp(5, 120), Ordering::Relaxed);
        }
    }

    fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }
}

struct HostSessionState {
    capture: Arc<CaptureControl>,
    enc_cfg: EncoderConfig,
    video_codec_pref: VideoCodecPreference,
    injector: Box<dyn InputInjector>,
    clipboard: ClipboardWorker,
    file_engine: FileTransferEngine,
    term_mgr: HostTerminalManager,
    tunnel_mgr: HostTunnelManager,
    next_transfer_id: u64,
    last_input_notice_at: Option<Instant>,
}

struct InitialDisplaySnapshot {
    dims: (u32, u32),
    is_headless: bool,
    display_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefinementKind {
    /// Immediately flush frames buffered inside an async HW encoder pipeline (e.g. Win10 MFT).
    AsyncDrain,
    /// Feed cached static frames so H.264 rate control lowers QP to razor-sharp text.
    ClarityPass,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameOrigin {
    Real,
    ForcedIdr,
    Prime,
    Refine(RefinementKind),
}

/// Two-phase idle frame refresher modeled after RustDesk's `StaticRefresh` + async-drain loop:
/// 1. When the active encoder runs an asynchronous pipeline (`is_async_pipeline() == true`),
///    drains up to `ASYNC_DRAIN_PASSES` frames immediately after screen updates stop so the
///    final stopped frame is never trapped inside the HW MFT queue.
/// 2. After `INITIAL_DELAY` (100 ms) of idle, feeds cached repeat frames at `>= 33 ms` intervals
///    up to a backend-appropriate convergence budget (`40` for HW H.264, `12` for SW OpenH264)
///    so H.264 rate control sharpens high-QP text blur without wasting idle bandwidth.
struct StaticRefinementTracker {
    active: bool,
    last_step_at: Option<Instant>,
    drain_attempts: u8,
    emitted_passes: u16,
    no_output_streak: u8,
    small_clarity_streak: u8,
}

impl StaticRefinementTracker {
    const ASYNC_DRAIN_PASSES: u8 = 3;
    const HW_CLARITY_BUDGET: u16 = 40;
    const SW_CLARITY_BUDGET: u16 = 12;
    const MAX_NO_OUTPUT_STREAK: u8 = 6;
    /// Stop static clarity passes early once 2 consecutive packets drop below 2 KB (text already
    /// razor-sharp), preventing 20 fps idle GPU churn and CBR VBV bit-reservoir inflation.
    const CLARITY_CONVERGED_MAX_BYTES: usize = 2048;
    const CLARITY_CONVERGED_STREAK: u8 = 2;
    const DRAIN_INTERVAL: Duration = Duration::from_millis(16);
    const INITIAL_DELAY: Duration = Duration::from_millis(100);
    const MIN_REPEAT_INTERVAL: Duration = Duration::from_millis(33);

    fn new() -> Self {
        Self {
            active: false,
            last_step_at: None,
            drain_attempts: 0,
            emitted_passes: 0,
            no_output_streak: 0,
            small_clarity_streak: 0,
        }
    }

    fn budget_for(backend: crate::codec::CodecBackend) -> u16 {
        match backend {
            crate::codec::CodecBackend::MediaFoundation
            | crate::codec::CodecBackend::Vaapi
            | crate::codec::CodecBackend::FfmpegD3d11va
            | crate::codec::CodecBackend::FfmpegDxva2 => Self::HW_CLARITY_BUDGET,
            crate::codec::CodecBackend::OpenH264
            | crate::codec::CodecBackend::FfmpegSoftware
            | crate::codec::CodecBackend::MediaCodec => Self::SW_CLARITY_BUDGET,
        }
    }

    fn on_real_frame(&mut self, now: Instant) {
        self.active = true;
        self.last_step_at = Some(now);
        self.drain_attempts = 0;
        self.emitted_passes = 0;
        self.no_output_streak = 0;
        self.small_clarity_streak = 0;
    }

    fn reset(&mut self) {
        self.active = false;
        self.last_step_at = None;
        self.drain_attempts = 0;
        self.emitted_passes = 0;
        self.no_output_streak = 0;
        self.small_clarity_streak = 0;
    }

    fn next_step(
        &mut self,
        now: Instant,
        frame_interval: Duration,
        backend: crate::codec::CodecBackend,
        is_async: bool,
    ) -> Option<RefinementKind> {
        if !self.active || self.no_output_streak >= Self::MAX_NO_OUTPUT_STREAK {
            return None;
        }
        let last = self.last_step_at?;
        let elapsed = now.saturating_duration_since(last);

        // Phase 1: flush frames buffered inside an async HW encoder (e.g. Win10 MF `is_async=true`).
        if is_async && self.drain_attempts < Self::ASYNC_DRAIN_PASSES {
            if elapsed < Self::DRAIN_INTERVAL {
                return None;
            }
            self.drain_attempts += 1;
            self.last_step_at = Some(now);
            return Some(RefinementKind::AsyncDrain);
        }

        // Phase 2: steady clarity convergence passes (capped at ~30 fps and backend budget).
        let budget = Self::budget_for(backend);
        if self.emitted_passes >= budget {
            self.active = false;
            return None;
        }
        let min_gap =
            if self.emitted_passes == 0 && self.drain_attempts == 0 && self.no_output_streak == 0 {
                Self::INITIAL_DELAY.max(frame_interval)
            } else {
                Self::MIN_REPEAT_INTERVAL.max(frame_interval)
            };
        if elapsed < min_gap {
            return None;
        }
        self.last_step_at = Some(now);
        Some(RefinementKind::ClarityPass)
    }

    fn on_step_result(
        &mut self,
        kind: RefinementKind,
        emitted_bytes: Option<usize>,
        backend: crate::codec::CodecBackend,
    ) {
        if let Some(bytes) = emitted_bytes {
            self.no_output_streak = 0;
            if kind == RefinementKind::ClarityPass {
                self.emitted_passes = self.emitted_passes.saturating_add(1);
                if bytes < Self::CLARITY_CONVERGED_MAX_BYTES {
                    self.small_clarity_streak = self.small_clarity_streak.saturating_add(1);
                } else {
                    self.small_clarity_streak = 0;
                }
                if self.emitted_passes >= Self::budget_for(backend)
                    || self.small_clarity_streak >= Self::CLARITY_CONVERGED_STREAK
                {
                    self.active = false;
                }
            }
        } else {
            self.no_output_streak = self.no_output_streak.saturating_add(1);
            if self.no_output_streak >= Self::MAX_NO_OUTPUT_STREAK {
                self.active = false;
            }
        }
    }
}

/// Host-side video-channel congestion & backpressure throttle.
/// Caps active encoder bitrate whenever the video TX queue overflows (`on_drop`), TCP/WSS write
/// latency spikes (`on_congestion`), or a hardware encoder significantly overshoots its CBR
/// target. Only actual dropped frames schedule a cooldown-throttled recovery IDR.
struct SendBackpressureThrottle {
    cap_bps: Option<u32>,
    last_congestion_at: Option<Instant>,
    last_cut_at: Option<Instant>,
    last_recover_at: Option<Instant>,
    last_idr_at: Option<Instant>,
    needs_recovery_idr: bool,
}

impl SendBackpressureThrottle {
    const FLOOR_BPS: u32 = 800_000;
    const CUT_COOLDOWN: Duration = Duration::from_millis(500);
    const IDR_COOLDOWN: Duration = Duration::from_millis(500);
    const RECOVERY_QUIET_WINDOW: Duration = Duration::from_secs(3);
    const RECOVERY_STEP_INTERVAL: Duration = Duration::from_secs(2);

    fn new() -> Self {
        Self {
            cap_bps: None,
            last_congestion_at: None,
            last_cut_at: None,
            last_recover_at: None,
            last_idr_at: None,
            needs_recovery_idr: false,
        }
    }

    fn on_congestion(&mut self, now: Instant, current_effective_bps: u32) {
        self.last_congestion_at = Some(now);
        let should_cut = self
            .last_cut_at
            .is_none_or(|t| now.saturating_duration_since(t) >= Self::CUT_COOLDOWN);
        if should_cut {
            self.last_cut_at = Some(now);
            let reduced = ((current_effective_bps as f64) * 0.70).round() as u32;
            let next_cap = reduced.max(Self::FLOOR_BPS);
            self.cap_bps = Some(self.cap_bps.map_or(next_cap, |c| c.min(next_cap)));
        }
    }

    fn on_drop(&mut self, now: Instant, current_effective_bps: u32) {
        self.needs_recovery_idr = true;
        self.on_congestion(now, current_effective_bps);
    }

    fn take_recovery_idr(&mut self, now: Instant, queue_has_room: bool) -> bool {
        if !self.needs_recovery_idr || !queue_has_room {
            return false;
        }
        let cooled_down = self
            .last_idr_at
            .is_none_or(|t| now.saturating_duration_since(t) >= Self::IDR_COOLDOWN);
        if !cooled_down {
            return false;
        }
        self.needs_recovery_idr = false;
        self.last_idr_at = Some(now);
        true
    }

    fn effective_bitrate(&mut self, now: Instant, desired_bps: u32) -> u32 {
        let Some(cap) = self.cap_bps else {
            return desired_bps;
        };
        if desired_bps <= cap {
            self.cap_bps = None;
            return desired_bps;
        }
        let quiet_ok = self
            .last_congestion_at
            .is_none_or(|t| now.saturating_duration_since(t) >= Self::RECOVERY_QUIET_WINDOW);
        let step_ok = self
            .last_recover_at
            .is_none_or(|t| now.saturating_duration_since(t) >= Self::RECOVERY_STEP_INTERVAL);
        if quiet_ok && step_ok {
            self.last_recover_at = Some(now);
            let step = (((cap as f64) * 0.20).round() as u32).max(250_000);
            let raised = cap.saturating_add(step);
            if raised >= desired_bps {
                self.cap_bps = None;
                return desired_bps;
            }
            self.cap_bps = Some(raised);
            return raised;
        }
        cap
    }
}

/// Universal runtime health monitor for hardware video encoders (vendor-agnostic).
/// Detects two failure modes that break low-latency remote desktop over relay links:
/// 1. Sustained CBR bitrate runaway (`>= 4x effective_bps` AND `>= 10 Mbps` across 2 consecutive
///    2-second motion windows) on any hardware encoder (H.265 or H.264).
/// 2. Silent runtime `ForceKeyFrame` failure on hardware H.265 encoders (no IDR emitted within 3
///    output packets after an explicit post-startup keyframe request, tolerating up to 2 frames of
///    async pipeline lag).
struct HwEncoderHealthMonitor {
    cbr_runaway_streak: u8,
    pending_forced_idr_misses: Option<u8>,
}

impl HwEncoderHealthMonitor {
    const CBR_RUNAWAY_MIN_BPS: u64 = 10_000_000;
    const CBR_RUNAWAY_STREAK_LIMIT: u8 = 2;
    const MAX_FORCE_IDR_LAG_MISSES: u8 = 3;

    fn new() -> Self {
        Self {
            cbr_runaway_streak: 0,
            pending_forced_idr_misses: None,
        }
    }

    fn reset(&mut self) {
        self.cbr_runaway_streak = 0;
        self.pending_forced_idr_misses = None;
    }

    fn on_forced_idr_requested(&mut self) {
        self.pending_forced_idr_misses.get_or_insert(0);
    }

    fn on_packet_emitted(&mut self, is_keyframe: bool) -> Option<&'static str> {
        if is_keyframe {
            self.pending_forced_idr_misses = None;
            return None;
        }
        if let Some(misses) = self.pending_forced_idr_misses.as_mut() {
            *misses = misses.saturating_add(1);
            if *misses >= Self::MAX_FORCE_IDR_LAG_MISSES {
                self.pending_forced_idr_misses = None;
                return Some("hardware H.265 encoder ignored runtime ForceKeyFrame");
            }
        }
        None
    }

    fn on_telemetry_window(
        &mut self,
        packets: u32,
        actual_bps: u64,
        effective_bps: u32,
    ) -> Option<&'static str> {
        let severe_runaway = packets >= 8
            && actual_bps >= Self::CBR_RUNAWAY_MIN_BPS
            && actual_bps > (effective_bps as u64).saturating_mul(4);
        if severe_runaway {
            self.cbr_runaway_streak = self.cbr_runaway_streak.saturating_add(1);
            if self.cbr_runaway_streak >= Self::CBR_RUNAWAY_STREAK_LIMIT {
                self.cbr_runaway_streak = 0;
                return Some("hardware encoder sustained runaway CBR bitrate");
            }
        } else {
            self.cbr_runaway_streak = 0;
        }
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn run_capture_encode_loop(
    mut capturer: Box<dyn ScreenCapturer>,
    mut encoder: Box<dyn crate::codec::VideoEncoder>,
    mut backend_kind: crate::codec::CodecBackend,
    effective_enc_cfg: EncoderConfig,
    initial_applied_bitrate: u32,
    reports_idle: bool,
    init: InitialDisplaySnapshot,
    preencoded: PrewarmedInitialFrame,
    ctrl: Arc<CaptureControl>,
    video_tx: mpsc::Sender<WireFrame>,
    cap_ctrl_tx: mpsc::Sender<ControlMsg>,
) {
    let mut applied_bitrate = initial_applied_bitrate;
    let mut backpressure = SendBackpressureThrottle::new();
    let mut hw_health = HwEncoderHealthMonitor::new();
    crate::codec::record_last_negotiated_host_codec(encoder.codec());
    let mut cached_frame: Option<crate::codec::BgraFrame> = preencoded.cached_frame;
    let mut emitted_any_packet = false;
    let mut consecutive_encode_errors: u32 = 0;
    let mut prime_frames_left: u8 = 0;
    let mut refinement = StaticRefinementTracker::new();
    let mut last_headless = init.is_headless;
    let mut last_dims = init.dims;
    let mut last_display_count = init.display_count;
    let mut last_display_count_check = Instant::now();

    let mut diag_window_start = Instant::now();
    let mut diag_captures: u32 = 0;
    let mut diag_cap_us: u64 = 0;
    let mut diag_encodes: u32 = 0;
    let mut diag_enc_us: u64 = 0;
    let mut diag_enc_packets: u32 = 0;
    let mut diag_enc_bytes: u64 = 0;
    let mut diag_packets: u32 = 0;
    let mut diag_bytes: u64 = 0;
    let mut diag_max_bytes: usize = 0;
    let mut diag_tx_drops: u32 = 0;
    let mut diag_max_tx_ms: u32 = 0;
    let mut initial_display_list_sent = false;

    if let Some(pkt) = preencoded.initial_idr {
        let pkt_len = pkt.data.len();
        let now = Instant::now();
        ctrl.force_idr.store(false, Ordering::Release);
        ctrl.mark_idr_emitted(now);
        emitted_any_packet = true;
        if reports_idle {
            refinement.on_real_frame(now);
        }
        diag_enc_packets = diag_enc_packets.saturating_add(1);
        diag_enc_bytes = diag_enc_bytes.saturating_add(pkt_len as u64);
        let wf = WireFrame::Video(pkt.into_video_frame(now_ms()));
        if video_tx.try_send(wf).is_err() {
            diag_tx_drops = diag_tx_drops.saturating_add(1);
            backpressure.on_drop(now, applied_bitrate);
        } else {
            diag_packets = diag_packets.saturating_add(1);
            diag_bytes = diag_bytes.saturating_add(pkt_len as u64);
            diag_max_bytes = diag_max_bytes.max(pkt_len);
        }
        // Send full display + resolution modes list right after frame #0 IDR is queued for TX
        // so `EnumDisplaySettingsW` never blocks first-frame latency.
        let dl = build_display_list(capturer.as_ref());
        if let ControlMsg::DisplayList { displays, .. } = &dl {
            last_display_count = displays.len();
        }
        last_display_count_check = Instant::now();
        if cap_ctrl_tx.try_send(dl).is_ok() {
            initial_display_list_sent = true;
        }
    }

    while !ctrl.stop.load(Ordering::Relaxed) {
            if ctrl.stream_paused.load(Ordering::Acquire) {
                refinement.reset();
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            let loop_start = Instant::now();
            if let Some(next_codec) = ctrl.take_pending_codec()
                && next_codec != encoder.codec()
            {
                let mut switch_cfg = effective_enc_cfg;
                switch_cfg.bitrate_bps = applied_bitrate;
                match create_encoder_for(next_codec, switch_cfg) {
                    Ok((mut switched, switched_backend)) => {
                        if reports_idle {
                            switched.set_skip_identical_frames(false);
                        }
                        let _ = switched.prewarm(last_dims.0, last_dims.1);
                        encoder = switched;
                        backend_kind = switched_backend;
                        crate::codec::record_last_negotiated_host_codec(encoder.codec());
                        consecutive_encode_errors = 0;
                        prime_frames_left = 0;
                        refinement.reset();
                        hw_health.reset();
                        ctrl.request_keyframe();
                        info!(
                            codec = encoder.codec().label(),
                            encoder = backend_kind.label(),
                            "switched active host video encoder codec"
                        );
                    }
                    Err(e) => {
                        warn!(
                            requested = next_codec.label(),
                            error = %e,
                            "failed to switch host video codec; keeping current encoder"
                        );
                    }
                }
            }
            let send_stall_ms = ctrl.take_video_send_stall_ms();
            if send_stall_ms > 0 {
                diag_max_tx_ms = diag_max_tx_ms.max(send_stall_ms);
                backpressure.on_congestion(loop_start, applied_bitrate);
            }
            if backpressure.take_recovery_idr(loop_start, video_tx.capacity() > 0) {
                ctrl.request_keyframe();
            }
            let desired_bps = ctrl.target_bitrate.load(Ordering::Relaxed);
            let effective_bps = backpressure.effective_bitrate(loop_start, desired_bps);
            if effective_bps != applied_bitrate {
                encoder.set_bitrate(effective_bps);
                applied_bitrate = effective_bps;
            }
            let cur_fps = ctrl.target_fps.load(Ordering::Relaxed).clamp(5, 120) as f32;
            let frame_interval = Duration::from_secs_f32(1.0 / cur_fps);

            let req_display = ctrl.pending_display.swap(-1, Ordering::AcqRel);
            if req_display >= 0 {
                if let Err(e) = capturer.select_display(req_display as u32) {
                    warn!(display = req_display, error = %e, "failed to switch display");
                } else {
                    if let Some(old) = cached_frame.take() {
                        capturer.recycle_frame(old);
                    }
                    prime_frames_left = 0;
                    refinement.reset();
                    ctrl.request_keyframe();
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

            let req_res = ctrl
                .pending_resolution
                .lock()
                .ok()
                .and_then(|mut slot| slot.take());
            if let Some((rw, rh)) = req_res {
                match capturer.set_resolution(rw, rh) {
                    Ok(()) => {
                        if let Some(old) = cached_frame.take() {
                            capturer.recycle_frame(old);
                        }
                        prime_frames_left = 0;
                        refinement.reset();
                        ctrl.request_keyframe();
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

            let (frame_to_encode, frame_origin) = if prime_frames_left > 0 && cached_frame.is_some()
            {
                // While priming an async HW encoder (e.g. Media Foundation MFT) for its initial
                // IDR, feed the cached frame directly instead of blocking inside DXGI capture.
                (cached_frame.as_ref(), Some(FrameOrigin::Prime))
            } else {
                let cap_t0 = Instant::now();
                let cap_res = capturer.capture_frame();
                match cap_res {
                    Ok(Some(bgra)) => {
                        diag_captures = diag_captures.saturating_add(1);
                        diag_cap_us = diag_cap_us
                            .saturating_add(cap_t0.elapsed().as_micros() as u64);
                        if let Some(old) = cached_frame.replace(bgra) {
                            capturer.recycle_frame(old);
                        }
                        if reports_idle {
                            refinement.on_real_frame(Instant::now());
                        }
                        (cached_frame.as_ref(), Some(FrameOrigin::Real))
                    }
                    Ok(None) => {
                        // When the desktop is idle (e.g. DXGI wait timeout), satisfy explicit
                        // keyframe requests, async HW MFT priming, or two-phase async drain +
                        // static clarity refinement (only while the send queue has spare headroom).
                        if ctrl.force_idr.load(Ordering::Acquire) {
                            (cached_frame.as_ref(), Some(FrameOrigin::ForcedIdr))
                        } else if prime_frames_left > 0 {
                            (cached_frame.as_ref(), Some(FrameOrigin::Prime))
                        } else if reports_idle
                            && cached_frame.is_some()
                            && video_tx.capacity() > 0
                            && let Some(kind) = refinement.next_step(
                                Instant::now(),
                                frame_interval,
                                backend_kind,
                                encoder.is_async_pipeline(),
                            )
                        {
                            (cached_frame.as_ref(), Some(FrameOrigin::Refine(kind)))
                        } else {
                            (None, None)
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, "screen capture error");
                        std::thread::sleep(Duration::from_millis(100));
                        (None, None)
                    }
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
                if cap_ctrl_tx.try_send(msg).is_err() {
                    // Best-effort cursor updates; drop under transient backpressure.
                }
            }

            if !initial_display_list_sent && frame_to_encode.is_none() {
                let dl = build_display_list(capturer.as_ref());
                if let ControlMsg::DisplayList { displays, .. } = &dl {
                    last_display_count = displays.len();
                }
                last_display_count_check = Instant::now();
                if cap_ctrl_tx.try_send(dl).is_ok() {
                    initial_display_list_sent = true;
                }
            }

            if let Some(bgra) = frame_to_encode {
                let idr = ctrl.force_idr.swap(false, Ordering::AcqRel);
                let monitor_h265 = encoder.codec() == VideoCodec::H265
                    && effective_enc_cfg.preference == crate::codec::CodecPreference::Auto
                    && backend_kind != crate::codec::CodecBackend::OpenH264;
                if monitor_h265 && idr && emitted_any_packet {
                    hw_health.on_forced_idr_requested();
                }
                let use_repeat = !idr
                    && matches!(
                        frame_origin,
                        Some(FrameOrigin::Prime | FrameOrigin::Refine(_))
                    );
                let enc_t0 = Instant::now();
                let mut encode_res = if use_repeat {
                    encoder.encode_repeat(bgra)
                } else {
                    encoder.encode(bgra, idr)
                };
                diag_encodes = diag_encodes.saturating_add(1);
                diag_enc_us = diag_enc_us.saturating_add(enc_t0.elapsed().as_micros() as u64);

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
                        crate::codec::record_last_negotiated_host_codec(encoder.codec());
                        hw_health.reset();
                        consecutive_encode_errors = 0;
                        prime_frames_left = 0;
                        encode_res = encoder.encode(bgra, true);
                    }
                }

                match encode_res {
                    Ok(Some(pkt)) => {
                        let pkt_len = pkt.data.len();
                        let pkt_is_idr = pkt.keyframe;
                        emitted_any_packet = true;
                        consecutive_encode_errors = 0;
                        prime_frames_left = 0;
                        if pkt_is_idr {
                            ctrl.mark_idr_emitted(Instant::now());
                        }
                        if monitor_h265
                            && encoder.codec() == VideoCodec::H265
                            && let Some(reason) = hw_health.on_packet_emitted(pkt_is_idr)
                        {
                            crate::codec::mark_hw_h265_encoder_unreliable(reason);
                            ctrl.request_codec_switch(VideoCodec::H264);
                        }
                        if let Some(FrameOrigin::Refine(kind)) = frame_origin {
                            refinement.on_step_result(kind, Some(pkt_len), backend_kind);
                        }
                        diag_enc_packets = diag_enc_packets.saturating_add(1);
                        diag_enc_bytes = diag_enc_bytes.saturating_add(pkt_len as u64);
                        let ts = now_ms();
                        let wf = WireFrame::Video(pkt.into_video_frame(ts));
                        if video_tx.try_send(wf).is_err() {
                            // Network backpressure: drop frame, step down bitrate locally, and
                            // schedule a cooldown-throttled recovery IDR once queue drains.
                            diag_tx_drops = diag_tx_drops.saturating_add(1);
                            backpressure.on_drop(Instant::now(), applied_bitrate);
                        } else {
                            diag_packets = diag_packets.saturating_add(1);
                            diag_bytes = diag_bytes.saturating_add(pkt_len as u64);
                            diag_max_bytes = diag_max_bytes.max(pkt_len);
                        }
                        if !initial_display_list_sent {
                            let dl = build_display_list(capturer.as_ref());
                            if let ControlMsg::DisplayList { displays, .. } = &dl {
                                last_display_count = displays.len();
                            }
                            last_display_count_check = Instant::now();
                            if cap_ctrl_tx.try_send(dl).is_ok() {
                                initial_display_list_sent = true;
                            }
                        }
                    }
                    Ok(None) => {
                        consecutive_encode_errors = 0;
                        if let Some(FrameOrigin::Refine(kind)) = frame_origin {
                            refinement.on_step_result(kind, None, backend_kind);
                        }
                        if idr {
                            // Async HW encoders may buffer the first keyframe until 1–3 more frames
                            // are fed; prime using the cached frame even on a static desktop.
                            prime_frames_left = 4;
                        } else {
                            prime_frames_left = prime_frames_left.saturating_sub(1);
                        }
                    }
                    Err(e) => {
                        if let Some(FrameOrigin::Refine(kind)) = frame_origin {
                            refinement.on_step_result(kind, None, backend_kind);
                        }
                        warn!(error = %e, "video encode error");
                    }
                }
            }

            if diag_window_start.elapsed() >= Duration::from_secs(2) {
                let now_diag = Instant::now();
                let elapsed_s = now_diag
                    .saturating_duration_since(diag_window_start)
                    .as_secs_f64()
                    .max(0.1);
                let actual_bps = ((diag_bytes as f64 * 8.0) / elapsed_s) as u64;
                let encoded_bps = ((diag_enc_bytes as f64 * 8.0) / elapsed_s) as u64;
                // Bitrate overshoot guard: if sustained motion (>=8 frames / 2s) exceeds 2.5x the
                // active bitrate target (e.g. a driver with loose CBR control), step down the
                // encoder target to protect relay links without forcing an extra IDR.
                if diag_enc_packets >= 8
                    && encoded_bps > (applied_bitrate as u64).saturating_mul(5) / 2
                {
                    backpressure.on_congestion(now_diag, applied_bitrate);
                    debug!(
                        codec = encoder.codec().label(),
                        actual_kbps = (encoded_bps / 1000) as u32,
                        effective_bps = applied_bitrate,
                        capped_bps = backpressure.effective_bitrate(now_diag, desired_bps),
                        "host video bitrate overshoot detected; stepping down target bitrate"
                    );
                }
                if effective_enc_cfg.preference == crate::codec::CodecPreference::Auto
                    && backend_kind != crate::codec::CodecBackend::OpenH264
                    && let Some(reason) =
                        hw_health.on_telemetry_window(diag_enc_packets, encoded_bps, applied_bitrate)
                {
                    if encoder.codec() == VideoCodec::H265 {
                        warn!(
                            actual_kbps = (encoded_bps / 1000) as u32,
                            effective_bps = applied_bitrate,
                            "hardware H.265 encoder failed CBR health check; switching session to H.264"
                        );
                        crate::codec::mark_hw_h265_encoder_unreliable(reason);
                        ctrl.request_codec_switch(VideoCodec::H264);
                    } else {
                        warn!(
                            codec = encoder.codec().label(),
                            encoder = backend_kind.label(),
                            encoded_kbps = (encoded_bps / 1000) as u32,
                            effective_bps = applied_bitrate,
                            "hardware H.264 encoder failed CBR health check; falling back to OpenH264 for this session"
                        );
                        let mut sw_cfg = effective_enc_cfg;
                        sw_cfg.bitrate_bps = applied_bitrate;
                        encoder = Box::new(crate::codec::OpenH264Encoder::new(sw_cfg));
                        if reports_idle {
                            encoder.set_skip_identical_frames(false);
                        }
                        backend_kind = crate::codec::CodecBackend::OpenH264;
                        crate::codec::record_last_negotiated_host_codec(encoder.codec());
                        hw_health.reset();
                        consecutive_encode_errors = 0;
                        prime_frames_left = 0;
                        refinement.reset();
                        ctrl.request_keyframe();
                    }
                }
                if tracing::enabled!(tracing::Level::DEBUG)
                    && (diag_captures > 0 || diag_encodes > 0 || diag_tx_drops > 0)
                {
                    let avg_cap_ms = if diag_captures > 0 {
                        (diag_cap_us as f64) / (diag_captures as f64) / 1000.0
                    } else {
                        0.0
                    };
                    let avg_enc_ms = if diag_encodes > 0 {
                        (diag_enc_us as f64) / (diag_encodes as f64) / 1000.0
                    } else {
                        0.0
                    };
                    let avg_kb = if diag_packets > 0 {
                        (diag_bytes as f64) / (diag_packets as f64) / 1024.0
                    } else {
                        0.0
                    };
                    debug!(
                        codec = encoder.codec().label(),
                        fps = format_args!("{:.1}", (diag_packets as f64) / elapsed_s),
                        kbps = (actual_bps / 1000) as u32,
                        avg_cap_ms = format_args!("{avg_cap_ms:.1}"),
                        avg_enc_ms = format_args!("{avg_enc_ms:.1}"),
                        avg_kb = format_args!("{avg_kb:.1}"),
                        max_kb = format_args!("{:.1}", (diag_max_bytes as f64) / 1024.0),
                        tx_drops = diag_tx_drops,
                        max_tx_ms = diag_max_tx_ms,
                        effective_bps = applied_bitrate,
                        desired_bps,
                        "host video pipeline telemetry"
                    );
                }
                diag_window_start = now_diag;
                diag_captures = 0;
                diag_cap_us = 0;
                diag_encodes = 0;
                diag_enc_us = 0;
                diag_enc_packets = 0;
                diag_enc_bytes = 0;
                diag_packets = 0;
                diag_bytes = 0;
                diag_max_bytes = 0;
                diag_tx_drops = 0;
                diag_max_tx_ms = 0;
            }

            let target_interval = if !emitted_any_packet || prime_frames_left > 0 {
                Duration::from_millis(2)
            } else if matches!(
                frame_origin,
                Some(FrameOrigin::Refine(RefinementKind::AsyncDrain))
            ) {
                Duration::from_millis(16)
            } else {
                frame_interval
            };
            let elapsed = loop_start.elapsed();
            if elapsed < target_interval {
                std::thread::sleep(target_interval - elapsed);
            }
    }
}

enum HostControlStep {
    Continue,
    SendFailed,
    ProtocolMismatch(String),
}

async fn handle_host_control_msg(
    msg: ControlMsg,
    state: &mut HostSessionState,
    ctrl_tx: &mut FrameSender,
) -> HostControlStep {
    match msg {
        ControlMsg::SessionHello {
            protocol_version,
            supported_codecs,
            ..
        } => {
            if protocol_version != PROTOCOL_VERSION {
                let reason = format!(
                    "protocol version mismatch (viewer v{protocol_version}, host v{PROTOCOL_VERSION}); please upgrade RelayDesk on both sides"
                );
                warn!(
                    viewer_version = protocol_version,
                    host_version = PROTOCOL_VERSION,
                    "closing host session due to protocol version mismatch"
                );
                let _ = ctrl_tx
                    .send(&WireFrame::Control(ControlMsg::HostNotice {
                        message: reason.clone(),
                    }))
                    .await;
                return HostControlStep::ProtocolMismatch(reason);
            }
            let negotiated = negotiate_video_codec(
                &supported_codecs,
                state.enc_cfg.preference,
                state.video_codec_pref,
                supports_hw_h265_encoder(),
            );
            state.capture.request_codec_switch(negotiated);
        }
        ControlMsg::SwitchVideoCodec { codec } => {
            let target = match codec {
                VideoCodec::H265 => negotiate_video_codec(
                    &[VideoCodec::H265],
                    state.enc_cfg.preference,
                    state.video_codec_pref,
                    supports_hw_h265_encoder(),
                ),
                VideoCodec::H264 => VideoCodec::H264,
            };
            state.capture.request_codec_switch(target);
        }
        ControlMsg::RequestKeyframe => state.capture.request_keyframe_from_peer(),
        ControlMsg::SetStreamPaused { paused } => state.capture.set_paused(paused),
        ControlMsg::SelectDisplay { index } => state.capture.select_display(index),
        ControlMsg::SetResolution { width, height } => {
            state.capture.request_resolution(width, height);
        }
        ControlMsg::SetQuality {
            bitrate_bps,
            max_fps,
        } => state.capture.set_quality(bitrate_bps, max_fps),
        ControlMsg::ClipboardText { text } => {
            state.clipboard.apply_text(text);
        }
        ControlMsg::ClipboardImage { png } => {
            state.clipboard.apply_image_png(png);
        }
        ControlMsg::Ping(ts) => {
            if ctrl_tx
                .send(&WireFrame::Control(ControlMsg::Pong(ts)))
                .await
                .is_err()
            {
                return HostControlStep::SendFailed;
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
            let (replies, events) = state.file_engine.handle_message(msg);
            for ev in events {
                if let TransferEvent::ClipboardFilesReady(paths) = ev {
                    state.clipboard.apply_files(paths);
                }
            }
            for r in replies {
                if ctrl_tx.send(&WireFrame::Control(r)).await.is_err() {
                    return HostControlStep::SendFailed;
                }
            }
        }
        ControlMsg::TerminalOpen { id, cols, rows } => {
            state.term_mgr.open(id, cols, rows);
        }
        ControlMsg::TerminalInput { id, data } => {
            state.term_mgr.write(id, &data);
        }
        ControlMsg::TerminalResize { id, cols, rows } => {
            state.term_mgr.resize(id, cols, rows);
        }
        ControlMsg::TerminalClose { id } => {
            state.term_mgr.close(id);
        }
        msg @ (ControlMsg::TunnelOpen { .. }
        | ControlMsg::TunnelData { .. }
        | ControlMsg::TunnelClose { .. }) => {
            state.tunnel_mgr.handle_message(msg);
        }
        other => {
            if let Err(e) = state.injector.apply_control(&other) {
                warn!(error = %e, "input injection error");
                let immediate = matches!(
                    other,
                    ControlMsg::SendCtrlAltDel | ControlMsg::SendKeyCombo { .. }
                );
                let should_notify = immediate
                    || state
                        .last_input_notice_at
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(8));
                if should_notify {
                    state.last_input_notice_at = Some(Instant::now());
                    let _ = ctrl_tx
                        .send(&WireFrame::Control(ControlMsg::HostNotice {
                            message: e.to_string(),
                        }))
                        .await;
                }
            }
        }
    }
    HostControlStep::Continue
}

async fn handle_host_clipboard_change(
    change: ClipboardChange,
    state: &mut HostSessionState,
    ctrl_tx: &mut FrameSender,
) -> bool {
    match change {
        ClipboardChange::Text(text) => ctrl_tx
            .send(&WireFrame::Control(ControlMsg::ClipboardText { text }))
            .await
            .is_ok(),
        ClipboardChange::ImagePng(png) => ctrl_tx
            .send(&WireFrame::Control(ControlMsg::ClipboardImage { png }))
            .await
            .is_ok(),
        ClipboardChange::Files { paths, truncated } => {
            if truncated > 0 {
                warn!(
                    kept = paths.len(),
                    skipped = truncated,
                    "host clipboard file selection truncated at 20 files"
                );
            }
            let batch_id = next_clipboard_batch_id();
            let batch_total = paths.len() as u32;
            let purpose = FileTransferPurpose::ClipboardStage {
                batch_id,
                batch_total,
            };
            for path in paths {
                let mut alloc = || {
                    state.next_transfer_id += 1;
                    state.next_transfer_id
                };
                let (msgs, _) = state.file_engine.enqueue_outgoing_path(
                    &mut alloc,
                    &path,
                    String::new(),
                    purpose,
                    relaydesk_proto::FileConflictPolicy::Rename,
                    false,
                );
                for m in msgs {
                    if ctrl_tx.send(&WireFrame::Control(m)).await.is_err() {
                        return false;
                    }
                }
            }
            true
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_host_session_with_shutdown(
    mut transport: DualSessionTransport,
    backend: Arc<dyn HostBackendFactory>,
    prewarmed: Option<PrewarmedSession>,
    enc_cfg: EncoderConfig,
    video_codec_pref: VideoCodecPreference,
    viewer_codecs_hello: Option<Vec<VideoCodec>>,
    hostname: &str,
    privacy_notice: Option<String>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    // Run platform backend + encoder initialization off Tokio async workers (and in parallel
    // with network handshakes when prewarmed by `accept_invited_session`).
    let mut prewarm = prewarmed
        .unwrap_or_else(|| PrewarmedSession::spawn(backend, enc_cfg, VideoCodec::H264));
    let io_meta = prewarm.await_io_meta().await?;
    let (init_w, init_h) = io_meta.init_dims;
    let injector = io_meta.injector;

    let target_codec = match viewer_codecs_hello.as_deref() {
        Some(codecs) => negotiate_video_codec(
            codecs,
            enc_cfg.preference,
            video_codec_pref,
            supports_hw_h265_encoder(),
        ),
        None => VideoCodec::H264,
    };
    let active_codec = if prewarm.prewarmed_codec() == target_codec {
        prewarm.prewarmed_codec()
    } else {
        target_codec
    };
    crate::codec::record_last_negotiated_host_codec(active_codec);

    transport
        .ctrl
        .tx
        .send(&WireFrame::Control(ControlMsg::SessionHello {
            protocol_version: PROTOCOL_VERSION,
            width: init_w,
            height: init_h,
            hostname: hostname.to_string(),
            os: std::env::consts::OS.to_string(),
            supported_codecs: vec![active_codec],
        }))
        .await?;
    if let Some(message) = privacy_notice {
        let _ = transport
            .ctrl
            .tx
            .send(&WireFrame::Control(ControlMsg::HostNotice { message }))
            .await;
    }

    let capture = CaptureControl::new(enc_cfg, prewarm.preencoded_idr_flag());
    let (video_tx, mut video_rx) = mpsc::channel::<WireFrame>(4);
    let (cap_ctrl_tx, mut cap_ctrl_rx) = mpsc::channel::<ControlMsg>(64);
    let capture_thread = prewarm.attach(Arc::clone(&capture), target_codec, video_tx, cap_ctrl_tx)?;

    let mut video_sender = transport.video.tx;
    let capture_for_tx = Arc::clone(&capture);
    let video_send_task = tokio::spawn(async move {
        while let Some(wf) = video_rx.recv().await {
            let send_t0 = Instant::now();
            if video_sender.send(&wf).await.is_err() {
                break;
            }
            let send_ms = send_t0.elapsed().as_millis().min(u32::MAX as u128) as u32;
            capture_for_tx.record_video_send_ms(send_ms);
        }
    });

    let mut ctrl_tx = transport.ctrl.tx;
    let mut ctrl_rx = transport.ctrl.rx;
    let (clipboard, mut clip_rx) = ClipboardWorker::spawn();
    let (aux_ctrl_tx, mut aux_ctrl_rx) = mpsc::channel::<ControlMsg>(256);
    let mut state = HostSessionState {
        capture,
        enc_cfg,
        video_codec_pref,
        injector,
        clipboard,
        file_engine: FileTransferEngine::new(),
        term_mgr: HostTerminalManager::new(aux_ctrl_tx.clone()),
        tunnel_mgr: HostTunnelManager::new(aux_ctrl_tx),
        next_transfer_id: 1_000_000,
        last_input_notice_at: None,
    };
    let mut clip_open = true;
    let mut cap_ctrl_open = true;
    let mut aux_ctrl_open = true;
    let mut protocol_err: Option<String> = None;

    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            biased;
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
            incoming = ctrl_rx.recv() => {
                match incoming {
                    Ok(Some(WireFrame::Control(msg))) => {
                        match handle_host_control_msg(msg, &mut state, &mut ctrl_tx).await {
                            HostControlStep::Continue => {}
                            HostControlStep::SendFailed => break,
                            HostControlStep::ProtocolMismatch(reason) => {
                                protocol_err = Some(reason);
                                break;
                            }
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => break,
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
                if !handle_host_clipboard_change(change, &mut state, &mut ctrl_tx).await {
                    break;
                }
            }
        }
    }

    state.capture.request_stop();
    state.term_mgr.close_all();
    ctrl_tx.close().await;
    video_send_task.abort();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = capture_thread.join();
    })
    .await;

    if let Some(reason) = protocol_err {
        anyhow::bail!("{reason}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_keyframe_requests_are_rate_limited_without_blocking_local_idr() {
        let ctrl = CaptureControl::new(EncoderConfig::default(), Arc::new(AtomicBool::new(true)));
        ctrl.force_idr.store(false, Ordering::Release);
        let t0 = Instant::now();
        ctrl.mark_idr_emitted(t0);

        // First pipelined startup request is deduplicated because initial IDR was pre-encoded.
        assert!(!ctrl.request_keyframe_from_peer_at(t0 + Duration::from_secs(2)));
        assert!(!ctrl.force_idr.load(Ordering::Acquire));

        // Subsequent peer request within PEER_IDR_COOLDOWN is suppressed.
        assert!(!ctrl.request_keyframe_from_peer_at(t0 + Duration::from_millis(400)));
        assert!(!ctrl.force_idr.load(Ordering::Acquire));

        // After cooldown elapses, peer request succeeds; immediate repeat is suppressed again.
        assert!(ctrl.request_keyframe_from_peer_at(t0 + CaptureControl::PEER_IDR_COOLDOWN));
        assert!(ctrl.force_idr.swap(false, Ordering::AcqRel));
        assert!(!ctrl.request_keyframe_from_peer_at(
            t0 + CaptureControl::PEER_IDR_COOLDOWN + Duration::from_millis(500)
        ));
        assert!(!ctrl.force_idr.load(Ordering::Acquire));

        // Local requests (e.g. display switch / unpause) bypass peer cooldown immediately.
        ctrl.request_keyframe();
        assert!(ctrl.force_idr.load(Ordering::Acquire));
    }

    #[test]
    fn send_backpressure_throttle_cuts_bitrate_throttles_idr_and_recovers() {
        let mut bp = SendBackpressureThrottle::new();
        let t0 = Instant::now();
        assert_eq!(bp.effective_bitrate(t0, 4_000_000), 4_000_000);
        assert!(!bp.take_recovery_idr(t0, true));

        // Burst of send drops within 500ms cuts bitrate once (0.7x) and emits one recovery IDR
        // only when queue has room and cooldown has passed.
        bp.on_drop(t0, 4_000_000);
        let cut1 = bp.effective_bitrate(t0, 4_000_000);
        assert_eq!(cut1, 2_800_000);
        bp.on_drop(t0 + Duration::from_millis(50), cut1);
        assert_eq!(bp.effective_bitrate(t0 + Duration::from_millis(50), 4_000_000), 2_800_000);
        assert!(!bp.take_recovery_idr(t0 + Duration::from_millis(60), false));
        assert!(bp.take_recovery_idr(t0 + Duration::from_millis(60), true));
        // Second drop immediately after IDR must wait for 500ms IDR cooldown.
        bp.on_drop(t0 + Duration::from_millis(100), cut1);
        assert!(!bp.take_recovery_idr(t0 + Duration::from_millis(200), true));
        assert!(bp.take_recovery_idr(t0 + Duration::from_millis(600), true));

        // Quiet period >= 3s starts relaxing the cap back up toward desired bitrate.
        let t_quiet = t0 + Duration::from_secs(4);
        let raised = bp.effective_bitrate(t_quiet, 4_000_000);
        assert!(raised > cut1);
        assert!(raised < 4_000_000);

        // Explicit user switch to a lower bitrate immediately clears the cap.
        assert_eq!(bp.effective_bitrate(t_quiet, 1_500_000), 1_500_000);
        assert_eq!(bp.effective_bitrate(t_quiet, 4_000_000), 4_000_000);

        // Non-drop congestion signal (send stall / CBR overshoot) caps bitrate cleanly without
        // requesting a redundant recovery IDR.
        let t_sig = t_quiet + Duration::from_secs(1);
        bp.on_congestion(t_sig, 4_000_000);
        assert_eq!(bp.effective_bitrate(t_sig, 4_000_000), 2_800_000);
        assert!(!bp.take_recovery_idr(t_sig + Duration::from_secs(1), true));

        // CaptureControl records only write stalls >= 150ms and keeps the max until drained.
        let ctrl = CaptureControl::new(EncoderConfig::default(), Arc::new(AtomicBool::new(false)));
        ctrl.record_video_send_ms(40);
        assert_eq!(ctrl.take_video_send_stall_ms(), 0);
        ctrl.record_video_send_ms(180);
        ctrl.record_video_send_ms(320);
        ctrl.record_video_send_ms(200);
        assert_eq!(ctrl.take_video_send_stall_ms(), 320);
        assert_eq!(ctrl.take_video_send_stall_ms(), 0);
    }

    #[test]
    fn hw_encoder_health_monitor_detects_cbr_runaway_and_broken_force_idr_with_async_lag_tolerance() {
        let mut mon = HwEncoderHealthMonitor::new();

        // Transient single-window spike or sub-10Mbps motion must NOT trip fallback.
        assert!(mon.on_telemetry_window(20, 18_000_000, 3_000_000).is_none());
        assert!(mon.on_telemetry_window(20, 3_500_000, 2_000_000).is_none());
        assert!(mon.on_telemetry_window(20, 9_500_000, 1_500_000).is_none());

        // Reset clears a partial CBR runaway streak so two fresh consecutive windows are required.
        assert!(mon.on_telemetry_window(20, 16_000_000, 2_700_000).is_none());
        mon.reset();
        assert!(mon.on_telemetry_window(20, 16_000_000, 2_700_000).is_none());
        assert!(mon.on_telemetry_window(20, 25_000_000, 1_890_000).is_some());

        // Runtime ForceKeyFrame tolerates up to 2 async-lag P-frames before the IDR arrives.
        mon.on_forced_idr_requested();
        assert!(mon.on_packet_emitted(false).is_none());
        assert!(mon.on_packet_emitted(false).is_none());
        assert!(mon.on_packet_emitted(true).is_none());

        // 3 consecutive non-IDR packets after ForceKeyFrame trips fallback cleanly.
        mon.on_forced_idr_requested();
        assert!(mon.on_packet_emitted(false).is_none());
        assert!(mon.on_packet_emitted(false).is_none());
        assert!(mon.on_packet_emitted(false).is_some());
    }

    #[test]
    fn static_refinement_drains_async_pipeline_and_converges_up_to_backend_budget() {
        use crate::codec::CodecBackend;

        let mut tracker = StaticRefinementTracker::new();
        let fps30 = Duration::from_millis(33);
        let t0 = Instant::now();

        // 1. Even a single real frame on an async HW encoder triggers Phase 1 async drain (3 passes)
        //    at 16ms spacing so buffered MFT frames are flushed out before Phase 2 clarity passes.
        tracker.on_real_frame(t0);
        assert_eq!(
            tracker.next_step(t0 + Duration::from_millis(10), fps30, CodecBackend::MediaFoundation, true),
            None
        );
        let mut cursor = t0;
        for _ in 0..StaticRefinementTracker::ASYNC_DRAIN_PASSES {
            cursor += Duration::from_millis(16);
            assert_eq!(
                tracker.next_step(cursor, fps30, CodecBackend::MediaFoundation, true),
                Some(RefinementKind::AsyncDrain)
            );
            tracker.on_step_result(
                RefinementKind::AsyncDrain,
                Some(512),
                CodecBackend::MediaFoundation,
            );
        }

        // Phase 2 runs up to HW_CLARITY_BUDGET (40) emitted clarity passes while frames are still
        // refining (>= 2 KB) at >=33ms spacing.
        for i in 0..StaticRefinementTracker::HW_CLARITY_BUDGET {
            assert_eq!(
                tracker.next_step(cursor + Duration::from_millis(10), fps30, CodecBackend::MediaFoundation, true),
                None
            );
            cursor += Duration::from_millis(33);
            assert_eq!(
                tracker.next_step(cursor, fps30, CodecBackend::MediaFoundation, true),
                Some(RefinementKind::ClarityPass),
                "expected clarity pass #{i}"
            );
            tracker.on_step_result(
                RefinementKind::ClarityPass,
                Some(8192),
                CodecBackend::MediaFoundation,
            );
        }
        // Silent once budget is reached.
        assert_eq!(
            tracker.next_step(cursor + Duration::from_secs(5), fps30, CodecBackend::MediaFoundation, true),
            None
        );

        // 2. Synchronous SW OpenH264 waits INITIAL_DELAY (100ms), uses smaller SW budget (12),
        //    and stops early if the encoder keeps skipping frames (`emitted_bytes = None`).
        let t2 = cursor + Duration::from_secs(2);
        tracker.on_real_frame(t2);
        assert_eq!(
            tracker.next_step(t2 + Duration::from_millis(50), fps30, CodecBackend::OpenH264, false),
            None
        );
        let mut t_sw = t2 + Duration::from_millis(100);
        for _ in 0..StaticRefinementTracker::MAX_NO_OUTPUT_STREAK {
            assert_eq!(
                tracker.next_step(t_sw, fps30, CodecBackend::OpenH264, false),
                Some(RefinementKind::ClarityPass)
            );
            tracker.on_step_result(RefinementKind::ClarityPass, None, CodecBackend::OpenH264);
            t_sw += Duration::from_millis(33);
        }
        assert_eq!(
            tracker.next_step(t_sw + Duration::from_secs(1), fps30, CodecBackend::OpenH264, false),
            None,
            "consecutive skipped outputs must terminate refinement early"
        );

        // 3. Clarity passes early-stop once 2 consecutive packets converge below 2 KB (after
        //    Phase 1 async drain finishes, even if drain packets themselves were tiny).
        let t3 = t_sw + Duration::from_secs(2);
        tracker.on_real_frame(t3);
        let mut c3 = t3;
        for _ in 0..StaticRefinementTracker::ASYNC_DRAIN_PASSES {
            c3 += Duration::from_millis(16);
            assert_eq!(
                tracker.next_step(c3, fps30, CodecBackend::MediaFoundation, true),
                Some(RefinementKind::AsyncDrain)
            );
            tracker.on_step_result(
                RefinementKind::AsyncDrain,
                Some(256),
                CodecBackend::MediaFoundation,
            );
        }
        for bytes in [12_000usize, 1_500, 4_000, 1_200, 600] {
            c3 += Duration::from_millis(33);
            assert_eq!(
                tracker.next_step(c3, fps30, CodecBackend::MediaFoundation, true),
                Some(RefinementKind::ClarityPass)
            );
            tracker.on_step_result(
                RefinementKind::ClarityPass,
                Some(bytes),
                CodecBackend::MediaFoundation,
            );
        }
        assert_eq!(
            tracker.next_step(c3 + Duration::from_secs(1), fps30, CodecBackend::MediaFoundation, true),
            None,
            "two consecutive <2KB clarity passes must stop idle refinement early"
        );

        // 4. Reset (display switch / pause) suppresses all pending passes.
        tracker.on_real_frame(c3 + Duration::from_secs(2));
        tracker.reset();
        assert_eq!(
            tracker.next_step(c3 + Duration::from_secs(3), fps30, CodecBackend::MediaFoundation, true),
            None
        );
    }

    struct DummyPrewarmCapturer {
        dropped: Arc<AtomicBool>,
    }

    impl Drop for DummyPrewarmCapturer {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    impl ScreenCapturer for DummyPrewarmCapturer {
        fn dimensions(&self) -> (u32, u32) {
            (320, 180)
        }

        fn capture_frame(&mut self) -> Result<Option<crate::codec::BgraFrame>> {
            Ok(Some(
                crate::codec::BgraFrame::from_tight(320, 180, vec![0x66; 320 * 180 * 4]).unwrap(),
            ))
        }
    }

    struct DummyPrewarmInjector;

    impl InputInjector for DummyPrewarmInjector {
        fn mouse_move(&mut self, _: f32, _: f32) -> Result<()> {
            Ok(())
        }
        fn mouse_button(&mut self, _: relaydesk_proto::MouseButton, _: bool) -> Result<()> {
            Ok(())
        }
        fn mouse_wheel(&mut self, _: f32, _: f32) -> Result<()> {
            Ok(())
        }
        fn key_event(&mut self, _: relaydesk_proto::UnifiedKeyCode, _: bool) -> Result<()> {
            Ok(())
        }
        fn text_input(&mut self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    struct DummyPrewarmFactory {
        dropped: Arc<AtomicBool>,
    }

    impl HostBackendFactory for DummyPrewarmFactory {
        fn create_session_io(&self) -> Result<(Box<dyn ScreenCapturer>, Box<dyn InputInjector>)> {
            Ok((
                Box::new(DummyPrewarmCapturer {
                    dropped: Arc::clone(&self.dropped),
                }),
                Box::new(DummyPrewarmInjector),
            ))
        }
    }

    #[tokio::test]
    async fn prewarmed_session_attaches_and_drops_cleanly_without_leaking_worker() {
        let enc_cfg = EncoderConfig {
            preference: crate::codec::CodecPreference::SoftwareOnly,
            ..Default::default()
        };

        // 1. Early drop (viewer never connects): prewarmed worker thread must exit and drop capturer.
        let dropped = Arc::new(AtomicBool::new(false));
        let mut abandoned = PrewarmedSession::spawn(
            Arc::new(DummyPrewarmFactory {
                dropped: Arc::clone(&dropped),
            }),
            enc_cfg,
            VideoCodec::H264,
        );
        let _ = abandoned.await_io_meta().await.unwrap();
        let worker = abandoned.worker_thread.take().unwrap();
        drop(abandoned);
        tokio::task::spawn_blocking(move || worker.join().unwrap())
            .await
            .unwrap();
        assert!(dropped.load(Ordering::SeqCst), "abandoned capturer must be dropped");

        // 2. Normal attach: pre-encodes initial IDR before attach, emits immediately, and deduplicates
        //    the single pipelined startup RequestKeyframe while honoring subsequent ones.
        let dropped2 = Arc::new(AtomicBool::new(false));
        let mut active = PrewarmedSession::spawn(
            Arc::new(DummyPrewarmFactory {
                dropped: Arc::clone(&dropped2),
            }),
            enc_cfg,
            VideoCodec::H264,
        );
        let meta = active.await_io_meta().await.unwrap();
        assert_eq!(meta.init_dims, (320, 180));
        let ready_flag = active.preencoded_idr_flag();
        let wait_deadline = Instant::now() + Duration::from_secs(3);
        while !ready_flag.load(Ordering::Acquire) && Instant::now() < wait_deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            ready_flag.load(Ordering::Acquire),
            "PrewarmedSession should pre-encode initial IDR before attach"
        );
        let ctrl = CaptureControl::new(enc_cfg, ready_flag);
        let (video_tx, mut video_rx) = mpsc::channel(4);
        let (cap_ctrl_tx, mut cap_ctrl_rx) = mpsc::channel(8);
        let handle = active
            .attach(Arc::clone(&ctrl), VideoCodec::H264, video_tx, cap_ctrl_tx)
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(3), video_rx.recv())
            .await
            .expect("first frame should arrive")
            .expect("video channel open");
        assert!(matches!(first, WireFrame::Video(vf) if vf.keyframe && vf.width == 320));
        let deferred_dl = tokio::time::timeout(Duration::from_secs(3), cap_ctrl_rx.recv())
            .await
            .expect("deferred DisplayList should arrive right after initial IDR")
            .expect("ctrl channel open");
        assert!(matches!(deferred_dl, ControlMsg::DisplayList { .. }));
        // Startup peer RequestKeyframe is deduplicated once; immediate repeat stays rate-limited
        // by PEER_IDR_COOLDOWN after the pre-encoded IDR, then is honored once cooldown elapses.
        ctrl.force_idr.store(false, Ordering::Release);
        ctrl.request_keyframe_from_peer();
        assert!(!ctrl.force_idr.load(Ordering::Acquire));
        assert!(!ctrl.request_keyframe_from_peer_at(Instant::now()));
        assert!(!ctrl.force_idr.load(Ordering::Acquire));
        assert!(ctrl.request_keyframe_from_peer_at(
            Instant::now() + CaptureControl::PEER_IDR_COOLDOWN
        ));
        assert!(ctrl.force_idr.load(Ordering::Acquire));
        ctrl.request_stop();
        tokio::task::spawn_blocking(move || handle.join().unwrap())
            .await
            .unwrap();
        assert!(dropped2.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn host_engine_hw_cache_refcount_is_idempotent_across_stop_and_drop() {
        let base = ACTIVE_HOST_ENGINES.load(Ordering::SeqCst);
        let cfg = HostConfig {
            device_id: "test-host-id".to_string(),
            device_name: "test-host".to_string(),
            server: None,
            auth_token: None,
            direct_port: 0,
            direct_token: None,
            encoder_cfg: EncoderConfig {
                preference: crate::codec::CodecPreference::SoftwareOnly,
                ..Default::default()
            },
            video_codec_preference: VideoCodecPreference::Auto,
            enable_lan_discovery: false,
            advertise_lan: false,
            privacy_blackout: false,
        };
        let backend = Arc::new(DummyPrewarmFactory {
            dropped: Arc::new(AtomicBool::new(false)),
        });
        let engine = HostEngine::start(cfg, backend).await.unwrap();
        assert_eq!(ACTIVE_HOST_ENGINES.load(Ordering::SeqCst), base + 1);

        // Calling stop(), stop_and_wait(), and Drop must only decrement once.
        engine.stop();
        assert_eq!(ACTIVE_HOST_ENGINES.load(Ordering::SeqCst), base);
        engine.stop_and_wait().await;
        assert_eq!(ACTIVE_HOST_ENGINES.load(Ordering::SeqCst), base);
        drop(engine);
        assert_eq!(ACTIVE_HOST_ENGINES.load(Ordering::SeqCst), base);
    }
}
