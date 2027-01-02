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
    ws_client::{ServerEndpoint, connect_relay_session_for_mode, connect_ws_endpoint},
};
use crate::tunnel::HostTunnelManager;
use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use relaydesk_proto::{
    AgentToServer, ControlMsg, FileTransferPurpose, PROTOCOL_VERSION, ServerToAgent, SessionMode,
    WireFrame,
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
                                let mode = transport.mode;
                                sc.fetch_add(1, Ordering::Relaxed);
                                if mode.uses_video() {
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
                                } else if let Err(e) =
                                    run_host_control_only_session(transport, &hn, sess_sd.clone())
                                        .await
                                {
                                    warn!(error = %e, ?mode, "LAN direct control-only session ended with error");
                                }
                                sc.fetch_sub(1, Ordering::Relaxed);
                                if mode.uses_video() && !*sess_sd.borrow() {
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
    mode: SessionMode,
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
        mode: SessionMode,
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
            let (_privacy_guard, privacy_notice) = if mode.uses_video() {
                let (g, n) = pc.acquire().await;
                (Some(g), n)
            } else {
                (None, None)
            };
            let invite = InvitedSession {
                endpoint,
                direct_listener,
                session_id,
                session_token,
                viewer_codecs,
                mode,
                backend,
                enc_cfg,
                video_codec_pref,
                hostname,
                privacy_notice,
                shutdown: shutdown.clone(),
            };
            if let Err(e) = accept_invited_session(invite).await {
                warn!(error = %e, ?mode, "invited session ended");
            }
            sc.fetch_sub(1, Ordering::Relaxed);
            if mode.uses_video() && !*shutdown.borrow() {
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
                                            mode,
                                        }) => {
                                            info!(
                                                %session_id,
                                                %viewer_name,
                                                ?viewer_codecs,
                                                ?mode,
                                                "received session invite"
                                            );
                                            ctx.spawn_invited_session(
                                                session_id,
                                                session_token,
                                                viewer_codecs,
                                                mode,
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

mod pipeline;
#[cfg(test)]
mod tests;

use pipeline::{CaptureControl, HostSessionState, PrewarmedSession};
/// Race LAN direct upgrade vs WSS relay so LAN traffic stays off the VPS while
/// off-LAN viewers connect over WSS without any extra round-trip.
/// Pre-warms both the capture/input backend and the H.264 encoder in parallel with
/// network handshakes so DXGI and Media Foundation setup are hidden behind pairing RTT.
async fn accept_invited_session(invite: InvitedSession) -> Result<()> {
    // Only prewarm capture/input/encoder pipelines for Desktop streaming sessions; headless
    // Terminal / FileTransfer sessions run strictly on the `ctrl` channel with zero video overhead.
    let prewarm = if invite.mode.uses_video() {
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
        Some(PrewarmedSession::spawn(
            Arc::clone(&invite.backend),
            invite.enc_cfg,
            prewarm_codec,
        ))
    } else {
        None
    };

    let lan_rx = invite
        .direct_listener
        .register_invite_token(invite.session_token.clone())
        .await;

    let mut relay_transport = connect_relay_session_for_mode(
        &invite.endpoint,
        &invite.session_id,
        &invite.session_token,
        "host",
        invite.mode,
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

    if !chosen.mode.uses_video() {
        return run_host_control_only_session(chosen, &invite.hostname, invite.shutdown).await;
    }

    run_host_session_with_shutdown(
        chosen,
        invite.backend,
        prewarm,
        invite.enc_cfg,
        invite.video_codec_pref,
        viewer_codecs_hello,
        &invite.hostname,
        invite.privacy_notice,
        invite.shutdown,
    )
    .await
}

/// Lightweight host session for headless `Terminal` / `FileTransfer` modes: runs strictly over
/// the single `ctrl` channel with zero screen capture, encoder, input injector, clipboard worker,
/// or privacy blackout.
async fn run_host_control_only_session(
    transport: DualSessionTransport,
    hostname: &str,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let mut ctrl_tx = transport.ctrl.tx;
    let mut ctrl_rx = transport.ctrl.rx;

    ctrl_tx
        .send(&WireFrame::Control(ControlMsg::SessionHello {
            protocol_version: PROTOCOL_VERSION,
            width: 0,
            height: 0,
            hostname: hostname.to_string(),
            os: std::env::consts::OS.to_string(),
            supported_codecs: Vec::new(),
        }))
        .await?;

    let (aux_ctrl_tx, mut aux_ctrl_rx) = mpsc::channel::<ControlMsg>(256);
    let mut file_engine = FileTransferEngine::new();
    let mut term_mgr = HostTerminalManager::new(aux_ctrl_tx.clone());
    let mut tunnel_mgr = HostTunnelManager::new(aux_ctrl_tx);
    let mut aux_ctrl_open = true;
    let mut protocol_err: Option<String> = None;

    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            incoming = ctrl_rx.recv() => {
                match incoming {
                    Ok(Some(WireFrame::Control(msg))) => match msg {
                        ControlMsg::SessionHello { protocol_version, .. } => {
                            if protocol_version != PROTOCOL_VERSION {
                                let reason = format!(
                                    "protocol version mismatch (viewer v{protocol_version}, host v{PROTOCOL_VERSION}); please upgrade RelayDesk on both sides"
                                );
                                let _ = ctrl_tx
                                    .send(&WireFrame::Control(ControlMsg::HostNotice {
                                        message: reason.clone(),
                                    }))
                                    .await;
                                protocol_err = Some(reason);
                                break;
                            }
                        }
                        ControlMsg::Ping(ts) => {
                            if ctrl_tx
                                .send(&WireFrame::Control(ControlMsg::Pong(ts)))
                                .await
                                .is_err()
                            {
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
                            let (replies, _) = file_engine.handle_message(msg);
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
                        _ => {}
                    },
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
        }
    }

    term_mgr.close_all();
    ctrl_tx.close().await;
    if let Some(reason) = protocol_err {
        anyhow::bail!("{reason}");
    }
    Ok(())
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

    let Some(video_ch) = transport.video else {
        anyhow::bail!("desktop session missing video channel");
    };
    let capture = CaptureControl::new(enc_cfg, prewarm.preencoded_idr_flag());
    let (video_tx, mut video_rx) = mpsc::channel::<WireFrame>(4);
    let (cap_ctrl_tx, mut cap_ctrl_rx) = mpsc::channel::<ControlMsg>(64);
    let capture_thread = prewarm.attach(Arc::clone(&capture), target_codec, video_tx, cap_ctrl_tx)?;

    let mut video_sender = video_ch.tx;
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
