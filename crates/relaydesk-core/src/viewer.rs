use crate::clipboard::{ClipboardChange, ClipboardWorker, is_clipboard_text_within_limit};
use crate::codec::{BgraFrame, CodecBackend, CodecPreference, OpenH264Decoder, create_decoder};
use crate::file_transfer::{FileTransferEngine, TransferEvent};
use crate::transport::{
    DualSessionTransport, TransportKind,
    api_client::RelayApiClient,
    lan::{DirectConnectError, connect_direct_lan},
    ws_client::{ServerEndpoint, connect_relay_session},
};
use crate::tunnel::{TunnelRuleInfo, ViewerTunnelManager};
use anyhow::Result;
use relaydesk_proto::{
    ControlMsg, DisplayInfo, DisplayResolution, FileConflictPolicy, FileEntry, FileTransferPurpose,
    WireFrame,
};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, mpsc};
use tracing::{info, warn};

const LAN_PROBE_TIMEOUT: Duration = Duration::from_millis(400);
/// Minimum spacing between coalesced `MouseMove` wire packets (~125 Hz cap).
/// Mouse clicks always flush any pending coordinate immediately before the click.
const MOUSE_MOVE_MIN_INTERVAL: Duration = Duration::from_millis(8);

/// Viewer video quality preset (sent to host via `ControlMsg::SetQuality`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QualityPreset {
    /// Dynamically adjusts target bitrate based on RTT and decoder frame drops.
    #[default]
    AutoAbr,
    Smooth,
    Balanced,
    High,
}

impl QualityPreset {
    pub const fn label(self) -> &'static str {
        match self {
            Self::AutoAbr => "Quality: Auto ABR",
            Self::Smooth => "Quality: Smooth (1.5M)",
            Self::Balanced => "Quality: Balanced (4M)",
            Self::High => "Quality: High (8M)",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::AutoAbr => Self::Smooth,
            Self::Smooth => Self::Balanced,
            Self::Balanced => Self::High,
            Self::High => Self::AutoAbr,
        }
    }

    pub const fn target_params(self) -> (u32, u8) {
        match self {
            Self::AutoAbr => (3_500_000, 30),
            Self::Smooth => (1_500_000, 24),
            Self::Balanced => (4_000_000, 30),
            Self::High => (8_000_000, 60),
        }
    }
}

/// Simple hysteresis-based Adaptive Bitrate (ABR) controller driven by RTT and dropped frames.
#[derive(Debug, Clone)]
pub struct AbrController {
    current_bps: u32,
    clean_intervals: u32,
}

impl Default for AbrController {
    fn default() -> Self {
        Self::new(3_500_000)
    }
}

impl AbrController {
    pub const MIN_BPS: u32 = 800_000;
    pub const MAX_BPS: u32 = 8_000_000;

    pub fn new(initial_bps: u32) -> Self {
        Self {
            current_bps: initial_bps.clamp(Self::MIN_BPS, Self::MAX_BPS),
            clean_intervals: 0,
        }
    }

    pub fn current_bps(&self) -> u32 {
        self.current_bps
    }

    /// Feed a 2-second telemetry sample; returns `Some(new_bps)` when target bitrate should change.
    pub fn on_sample(&mut self, rtt_ms: u64, dropped_frames: u64) -> Option<u32> {
        let prev = self.current_bps;
        if dropped_frames > 0 || rtt_ms >= 150 {
            self.clean_intervals = 0;
            let next = ((self.current_bps as f64) * 0.72).round() as u32;
            self.current_bps = next.clamp(Self::MIN_BPS, Self::MAX_BPS);
        } else if rtt_ms >= 90 {
            self.clean_intervals = 0;
            let next = ((self.current_bps as f64) * 0.88).round() as u32;
            self.current_bps = next.clamp(Self::MIN_BPS, Self::MAX_BPS);
        } else if rtt_ms < 60 {
            self.clean_intervals += 1;
            if self.clean_intervals >= 3 {
                self.clean_intervals = 0;
                let next = self.current_bps.saturating_add(500_000);
                self.current_bps = next.clamp(Self::MIN_BPS, Self::MAX_BPS);
            }
        }
        (self.current_bps.abs_diff(prev) >= 200_000).then_some(self.current_bps)
    }
}

/// Reconnectable target description used by `ViewerSession::connect_managed`.
#[derive(Debug, Clone)]
pub enum ConnectTarget {
    Relay {
        endpoint: ServerEndpoint,
        auth_token: String,
        target_device_id: String,
    },
    DirectLan {
        ip: String,
        port: u16,
        direct_token: String,
    },
}

#[derive(Debug)]
pub enum ViewerEvent {
    Connected {
        transport: TransportKind,
        hostname: String,
        os: String,
        width: u32,
        height: u32,
        decoder_backend: &'static str,
    },
    Frame(BgraFrame),
    Displays {
        displays: Vec<DisplayInfo>,
        active_index: u32,
        modes: Vec<DisplayResolution>,
        is_headless: bool,
    },
    ResolutionChanged {
        ok: bool,
        width: u32,
        height: u32,
        error: Option<String>,
    },
    CursorShape {
        width: u32,
        height: u32,
        hotspot_x: i32,
        hotspot_y: i32,
        bgra: Vec<u8>,
    },
    CursorPos {
        x_norm: f32,
        y_norm: f32,
        visible: bool,
    },
    Clipboard(String),
    FileList {
        path: String,
        parent: Option<String>,
        entries: Vec<FileEntry>,
        error: Option<String>,
    },
    TransferProgress {
        id: u64,
        name: String,
        done_bytes: u64,
        total_bytes: u64,
        is_upload: bool,
    },
    TransferFinished {
        id: u64,
        name: String,
        ok: bool,
        detail: String,
        is_upload: bool,
    },
    TerminalOutput {
        id: u32,
        data: Vec<u8>,
    },
    TerminalClosed {
        id: u32,
        exit_code: Option<i32>,
        error: Option<String>,
    },
    TunnelsUpdated(Vec<TunnelRuleInfo>),
    Notice(String),
    DecoderChanged(&'static str),
    Stats {
        fps: f32,
        rtt_ms: u64,
        kbps: u32,
    },
    Reconnecting {
        attempt: u32,
        delay_secs: u64,
        reason: String,
    },
    Disconnected(String),
}

enum ViewerCommand {
    SendControl(ControlMsg),
    SetQualityPreset(QualityPreset),
    UploadPath {
        local_path: PathBuf,
        remote_dest_dir: String,
        conflict: FileConflictPolicy,
    },
    DownloadPath {
        remote_path: String,
        local_dest_dir: PathBuf,
        conflict: FileConflictPolicy,
    },
    CancelTransfer(u64),
    AddTunnel {
        local_port: u16,
        target_host: String,
        target_port: u16,
    },
    RemoveTunnel(u32),
}

#[derive(Clone)]
pub struct ViewerHandle {
    cmd_tx: mpsc::Sender<ViewerCommand>,
    latest_mouse: Arc<Mutex<Option<(f32, f32)>>>,
    mouse_wake: Arc<Notify>,
    pending_releases: Arc<Mutex<VecDeque<ControlMsg>>>,
    release_wake: Arc<Notify>,
    closed: Arc<AtomicBool>,
    auto_reconnect: Arc<AtomicBool>,
    reconnect_wake: Arc<Notify>,
}

fn is_release_event(msg: &ControlMsg) -> bool {
    matches!(
        msg,
        ControlMsg::KeyEvent { down: false, .. } | ControlMsg::MouseButton { down: false, .. }
    )
}

fn matching_release_for_press(msg: &ControlMsg) -> Option<ControlMsg> {
    match *msg {
        ControlMsg::KeyEvent { code, down: true } => Some(ControlMsg::KeyEvent {
            code,
            down: false,
        }),
        ControlMsg::MouseButton { button, down: true } => Some(ControlMsg::MouseButton {
            button,
            down: false,
        }),
        _ => None,
    }
}

impl ViewerHandle {
    pub fn send_control(&self, msg: ControlMsg) {
        if self.closed.load(Ordering::Relaxed) {
            return;
        }
        if let ControlMsg::ClipboardText { ref text } = msg
            && !is_clipboard_text_within_limit(text) {
                warn!(
                    bytes = text.len(),
                    "skipping oversized or empty ClipboardText frame"
                );
                return;
            }
        // Coalesce high-frequency pointer moves (e.g. 500–1000 Hz mice) into a single
        // latest-coordinate slot so the control channel never backs up with stale moves.
        if let ControlMsg::MouseMove { x_norm, y_norm } = msg {
            if let Ok(mut slot) = self.latest_mouse.lock() {
                *slot = Some((x_norm, y_norm));
            }
            self.mouse_wake.notify_one();
            return;
        }
        let stale_release = matching_release_for_press(&msg);
        let send_res = if let Some(rel) = stale_release {
            // Hold `pending_releases` across `try_send` so a concurrent drain cannot race
            // an older release ahead of this new press.
            if let Ok(mut q) = self.pending_releases.lock() {
                let res = self.cmd_tx.try_send(ViewerCommand::SendControl(msg));
                if res.is_ok() {
                    q.retain(|item| item != &rel);
                }
                res
            } else {
                self.cmd_tx.try_send(ViewerCommand::SendControl(msg))
            }
        } else {
            self.cmd_tx.try_send(ViewerCommand::SendControl(msg))
        };
        match send_res {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(ViewerCommand::SendControl(msg)))
                if is_release_event(&msg) =>
            {
                // Never drop key-up / mouse-button-up events under transient backpressure; queue
                // deduplicated fallback releases and drain once `cmd_rx` catches up (preserving order).
                if let Ok(mut q) = self.pending_releases.lock()
                    && !q.contains(&msg) {
                        q.push_back(msg);
                    }
                self.release_wake.notify_one();
            }
            Err(_) => {}
        }
    }

    pub fn send_key_combo(&self, keys: Vec<relaydesk_proto::UnifiedKeyCode>) {
        if !keys.is_empty() {
            self.send_control(ControlMsg::SendKeyCombo { keys });
        }
    }

    pub fn send_text(&self, text: String) {
        if !text.is_empty() {
            self.send_control(ControlMsg::TextInput { text });
        }
    }

    pub fn send_clipboard_text(&self, text: String) {
        if !text.is_empty() {
            self.send_control(ControlMsg::ClipboardText { text });
        }
    }

    pub fn request_keyframe(&self) {
        self.send_control(ControlMsg::RequestKeyframe);
    }

    pub fn set_stream_paused(&self, paused: bool) {
        self.send_control(ControlMsg::SetStreamPaused { paused });
        if !paused {
            self.send_control(ControlMsg::RequestKeyframe);
        }
    }

    pub fn select_display(&self, index: u32) {
        self.send_control(ControlMsg::SelectDisplay { index });
    }

    pub fn set_resolution(&self, width: u32, height: u32) {
        self.send_control(ControlMsg::SetResolution { width, height });
    }

    pub fn set_quality_preset(&self, preset: QualityPreset) {
        if !self.closed.load(Ordering::Relaxed) {
            let _ = self.cmd_tx.try_send(ViewerCommand::SetQualityPreset(preset));
        }
    }

    pub fn set_auto_reconnect(&self, enabled: bool) {
        self.auto_reconnect.store(enabled, Ordering::Release);
        if !enabled {
            self.reconnect_wake.notify_one();
        }
    }

    /// Immediately interrupt any reconnect backoff timer and attempt connecting right now.
    pub fn reconnect_now(&self) {
        self.reconnect_wake.notify_one();
    }

    pub fn list_files(&self, path: String) {
        self.send_control(ControlMsg::FileListRequest { path });
    }

    pub fn mkdir(&self, path: String) {
        self.send_control(ControlMsg::FileMkdirRequest { path });
    }

    pub fn rename_remote(&self, old_path: String, new_path: String) {
        self.send_control(ControlMsg::FileRenameRequest { old_path, new_path });
    }

    pub fn delete_remote(&self, path: String) {
        self.send_control(ControlMsg::FileDeleteRequest { path });
    }

    pub fn upload_file(&self, local_path: PathBuf, remote_dest_dir: String) -> bool {
        self.upload_path(local_path, remote_dest_dir, FileConflictPolicy::Rename)
    }

    pub fn upload_path(
        &self,
        local_path: PathBuf,
        remote_dest_dir: String,
        conflict: FileConflictPolicy,
    ) -> bool {
        if self.closed.load(Ordering::Relaxed) {
            return false;
        }
        self.cmd_tx
            .try_send(ViewerCommand::UploadPath {
                local_path,
                remote_dest_dir,
                conflict,
            })
            .is_ok()
    }

    pub fn download_file(&self, remote_path: String, local_dest_dir: PathBuf) {
        self.download_path(remote_path, local_dest_dir, FileConflictPolicy::Rename);
    }

    pub fn download_path(
        &self,
        remote_path: String,
        local_dest_dir: PathBuf,
        conflict: FileConflictPolicy,
    ) {
        if !self.closed.load(Ordering::Relaxed) {
            let _ = self.cmd_tx.try_send(ViewerCommand::DownloadPath {
                remote_path,
                local_dest_dir,
                conflict,
            });
        }
    }

    pub fn cancel_transfer(&self, id: u64) {
        if !self.closed.load(Ordering::Relaxed) {
            let _ = self.cmd_tx.try_send(ViewerCommand::CancelTransfer(id));
        }
    }

    pub fn open_terminal(&self, id: u32, cols: u16, rows: u16) {
        self.send_control(ControlMsg::TerminalOpen { id, cols, rows });
    }

    pub fn terminal_input(&self, id: u32, data: Vec<u8>) {
        self.send_control(ControlMsg::TerminalInput { id, data });
    }

    pub fn terminal_resize(&self, id: u32, cols: u16, rows: u16) {
        self.send_control(ControlMsg::TerminalResize { id, cols, rows });
    }

    pub fn close_terminal(&self, id: u32) {
        self.send_control(ControlMsg::TerminalClose { id });
    }

    pub fn add_tunnel(&self, local_port: u16, target_host: String, target_port: u16) {
        if !self.closed.load(Ordering::Relaxed) {
            let _ = self.cmd_tx.try_send(ViewerCommand::AddTunnel {
                local_port,
                target_host,
                target_port,
            });
        }
    }

    pub fn remove_tunnel(&self, rule_id: u32) {
        if !self.closed.load(Ordering::Relaxed) {
            let _ = self.cmd_tx.try_send(ViewerCommand::RemoveTunnel(rule_id));
        }
    }

    pub fn disconnect(&self) {
        self.auto_reconnect.store(false, Ordering::Release);
        self.closed.store(true, Ordering::Release);
        self.reconnect_wake.notify_one();
    }
}

pub struct ViewerSession;

impl ViewerSession {
    /// Prepare a managed viewer session without immediately calling `tokio::spawn`.
    ///
    /// Useful for UI event handlers (such as NSH `on_press` callbacks) that run outside a Tokio
    /// runtime guard: the returned `ViewerHandle` and `Receiver<ViewerEvent>` can be wired into UI
    /// state synchronously, and the returned driver future spawned once inside a Tokio context.
    pub fn prepare_managed(
        target: ConnectTarget,
        codec_pref: CodecPreference,
    ) -> (
        ViewerHandle,
        mpsc::Receiver<ViewerEvent>,
        impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let (event_tx, event_rx) = mpsc::channel::<ViewerEvent>(64);
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<ViewerCommand>(256);
        let latest_mouse = Arc::new(Mutex::new(None));
        let mouse_wake = Arc::new(Notify::new());
        let pending_releases = Arc::new(Mutex::new(VecDeque::new()));
        let release_wake = Arc::new(Notify::new());
        let closed = Arc::new(AtomicBool::new(false));
        let auto_reconnect = Arc::new(AtomicBool::new(true));
        let reconnect_wake = Arc::new(Notify::new());
        let handle = ViewerHandle {
            cmd_tx: cmd_tx.clone(),
            latest_mouse: Arc::clone(&latest_mouse),
            mouse_wake: Arc::clone(&mouse_wake),
            pending_releases: Arc::clone(&pending_releases),
            release_wake: Arc::clone(&release_wake),
            closed: Arc::clone(&closed),
            auto_reconnect: Arc::clone(&auto_reconnect),
            reconnect_wake: Arc::clone(&reconnect_wake),
        };

        let driver = async move {
            let mut quality_preset = QualityPreset::AutoAbr;
            let mut attempt: u32 = 0;

            loop {
                if closed.load(Ordering::Acquire) {
                    let _ = event_tx
                        .send(ViewerEvent::Disconnected("disconnected by user".into()))
                        .await;
                    break;
                }

                let connect_res = connect_target(&target).await;
                let (disconnect_reason, fatal_rejection) = match connect_res {
                    Ok(transport) => {
                        attempt = 0;
                        let r = run_viewer_transport(
                            transport,
                            codec_pref,
                            &event_tx,
                            &cmd_tx,
                            &mut cmd_rx,
                            &latest_mouse,
                            &mouse_wake,
                            &pending_releases,
                            &release_wake,
                            &closed,
                            &mut quality_preset,
                        )
                        .await;
                        (r, false)
                    }
                    Err(e) => {
                        if let Some(rejected) = e.downcast_ref::<DirectConnectError>() {
                            (rejected.to_string(), true)
                        } else {
                            (format!("connect failed: {e}"), false)
                        }
                    }
                };

                if fatal_rejection
                    || closed.load(Ordering::Acquire)
                    || !auto_reconnect.load(Ordering::Acquire)
                {
                    let _ = event_tx
                        .send(ViewerEvent::Disconnected(disconnect_reason))
                        .await;
                    break;
                }

                attempt = attempt.saturating_add(1);
                let delay_secs = match attempt {
                    1 => 2,
                    2 => 4,
                    3 => 8,
                    _ => 15,
                };
                let _ = event_tx
                    .send(ViewerEvent::Reconnecting {
                        attempt,
                        delay_secs,
                        reason: disconnect_reason,
                    })
                    .await;

                // Drain queued user commands while waiting (e.g. quality change) and wake early on
                // `reconnect_now()` or `disconnect()`.
                let sleep = tokio::time::sleep(Duration::from_secs(delay_secs));
                tokio::pin!(sleep);
                loop {
                    tokio::select! {
                        _ = &mut sleep => break,
                        _ = reconnect_wake.notified() => break,
                        Some(cmd) = cmd_rx.recv() => {
                            if let ViewerCommand::SetQualityPreset(p) = cmd {
                                quality_preset = p;
                            }
                        }
                    }
                    if closed.load(Ordering::Acquire) {
                        break;
                    }
                }
            }
        };

        (handle, event_rx, driver)
    }

    /// Connect with automatic exponential-backoff reconnect on network drop or remote reboot.
    /// Returns immediately with a persistent `(ViewerHandle, Receiver<ViewerEvent>)`.
    pub fn connect_managed(
        target: ConnectTarget,
        codec_pref: CodecPreference,
    ) -> (ViewerHandle, mpsc::Receiver<ViewerEvent>) {
        let (handle, event_rx, driver) = Self::prepare_managed(target, codec_pref);
        tokio::spawn(driver);
        (handle, event_rx)
    }

    /// Connect to a remote device registered on the relay server (single-shot).
    /// Automatically probes LAN direct first (400ms timeout) and falls back to WSS relay.
    pub async fn connect_via_relay(
        api: &RelayApiClient,
        auth_token: &str,
        target_device_id: &str,
    ) -> Result<(ViewerHandle, mpsc::Receiver<ViewerEvent>)> {
        Self::connect_via_relay_with_codec(api, auth_token, target_device_id, CodecPreference::Auto)
            .await
    }

    pub async fn connect_via_relay_with_codec(
        api: &RelayApiClient,
        auth_token: &str,
        target_device_id: &str,
        codec_pref: CodecPreference,
    ) -> Result<(ViewerHandle, mpsc::Receiver<ViewerEvent>)> {
        let transport = connect_relay_or_lan(api, auth_token, target_device_id).await?;
        Ok(Self::start_with_transport_and_codec(transport, codec_pref))
    }

    /// Connect directly to a LAN host `ip:port` with zero relay server involvement (single-shot).
    pub async fn connect_direct_lan(
        ip: &str,
        port: u16,
        direct_token: &str,
    ) -> Result<(ViewerHandle, mpsc::Receiver<ViewerEvent>)> {
        Self::connect_direct_lan_with_codec(ip, port, direct_token, CodecPreference::Auto).await
    }

    pub async fn connect_direct_lan_with_codec(
        ip: &str,
        port: u16,
        direct_token: &str,
        codec_pref: CodecPreference,
    ) -> Result<(ViewerHandle, mpsc::Receiver<ViewerEvent>)> {
        let transport = connect_direct_lan(
            &[ip.to_string()],
            port,
            direct_token,
            Duration::from_secs(3),
        )
        .await?;
        Ok(Self::start_with_transport_and_codec(transport, codec_pref))
    }

    pub fn start_with_transport(
        transport: DualSessionTransport,
    ) -> (ViewerHandle, mpsc::Receiver<ViewerEvent>) {
        Self::start_with_transport_and_codec(transport, CodecPreference::Auto)
    }

    pub fn start_with_transport_and_codec(
        transport: DualSessionTransport,
        codec_pref: CodecPreference,
    ) -> (ViewerHandle, mpsc::Receiver<ViewerEvent>) {
        let (event_tx, event_rx) = mpsc::channel::<ViewerEvent>(64);
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<ViewerCommand>(256);
        let latest_mouse = Arc::new(Mutex::new(None));
        let mouse_wake = Arc::new(Notify::new());
        let pending_releases = Arc::new(Mutex::new(VecDeque::new()));
        let release_wake = Arc::new(Notify::new());
        let closed = Arc::new(AtomicBool::new(false));
        let auto_reconnect = Arc::new(AtomicBool::new(false));
        let reconnect_wake = Arc::new(Notify::new());
        let handle = ViewerHandle {
            cmd_tx: cmd_tx.clone(),
            latest_mouse: Arc::clone(&latest_mouse),
            mouse_wake: Arc::clone(&mouse_wake),
            pending_releases: Arc::clone(&pending_releases),
            release_wake: Arc::clone(&release_wake),
            closed: Arc::clone(&closed),
            auto_reconnect,
            reconnect_wake,
        };

        tokio::spawn(async move {
            let mut preset = QualityPreset::AutoAbr;
            let reason = run_viewer_transport(
                transport,
                codec_pref,
                &event_tx,
                &cmd_tx,
                &mut cmd_rx,
                &latest_mouse,
                &mouse_wake,
                &pending_releases,
                &release_wake,
                &closed,
                &mut preset,
            )
            .await;
            closed.store(true, Ordering::Release);
            let _ = event_tx.send(ViewerEvent::Disconnected(reason)).await;
        });

        (handle, event_rx)
    }
}

async fn connect_target(target: &ConnectTarget) -> Result<DualSessionTransport> {
    match target {
        ConnectTarget::Relay {
            endpoint,
            auth_token,
            target_device_id,
        } => {
            let api = RelayApiClient::new(endpoint.clone())?;
            connect_relay_or_lan(&api, auth_token, target_device_id).await
        }
        ConnectTarget::DirectLan {
            ip,
            port,
            direct_token,
        } => {
            connect_direct_lan(
                std::slice::from_ref(ip),
                *port,
                direct_token,
                Duration::from_secs(3),
            )
            .await
        }
    }
}

async fn connect_relay_or_lan(
    api: &RelayApiClient,
    auth_token: &str,
    target_device_id: &str,
) -> Result<DualSessionTransport> {
    let session = api.create_session(auth_token, target_device_id).await?;
    if let Some(port) = session
        .target_direct_port
        .filter(|_| !session.target_lan_addrs.is_empty())
    {
        match connect_direct_lan(
            &session.target_lan_addrs,
            port,
            &session.session_token,
            LAN_PROBE_TIMEOUT,
        )
        .await
        {
            Ok(lan_t) => {
                info!(%target_device_id, "viewer connected via LAN direct");
                Ok(lan_t)
            }
            Err(_) => {
                info!(%target_device_id, "LAN direct unavailable; falling back to WSS relay");
                connect_relay_session(
                    api.endpoint(),
                    &session.session_id,
                    &session.session_token,
                    "viewer",
                )
                .await
            }
        }
    } else {
        connect_relay_session(
            api.endpoint(),
            &session.session_id,
            &session.session_token,
            "viewer",
        )
        .await
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_viewer_transport(
    transport: DualSessionTransport,
    codec_pref: CodecPreference,
    event_tx: &mpsc::Sender<ViewerEvent>,
    cmd_tx: &mpsc::Sender<ViewerCommand>,
    cmd_rx: &mut mpsc::Receiver<ViewerCommand>,
    latest_mouse: &Arc<Mutex<Option<(f32, f32)>>>,
    mouse_wake: &Arc<Notify>,
    pending_releases: &Arc<Mutex<VecDeque<ControlMsg>>>,
    release_wake: &Arc<Notify>,
    closed: &Arc<AtomicBool>,
    quality_preset: &mut QualityPreset,
) -> String {
    let kind = transport.kind;
    let mut video_rx = transport.video.rx;
    let mut ctrl_tx = transport.ctrl.tx;
    let mut ctrl_rx = transport.ctrl.rx;

    // Kick off the session immediately (also wakes the host's relay branch).
    if let Err(e) = ctrl_tx
        .send(&WireFrame::Control(ControlMsg::RequestKeyframe))
        .await
    {
        return format!("handshake failed: {e}");
    }

    // Apply initial/persisted quality preset right away.
    let (init_bps, init_fps) = quality_preset.target_params();
    let _ = ctrl_tx
        .send(&WireFrame::Control(ControlMsg::SetQuality {
            bitrate_bps: init_bps,
            max_fps: init_fps,
        }))
        .await;

    let rtt_ms = Arc::new(AtomicU64::new(0));
    let bytes_in = Arc::new(AtomicU64::new(0));
    let frames_decoded = Arc::new(AtomicU64::new(0));
    let frames_dropped = Arc::new(AtomicU64::new(0));

    // Dedicated blocking H.264 decode thread so UI & Tokio tasks never block.
    let (raw_nal_tx, raw_nal_rx) = std::sync::mpsc::sync_channel::<bytes::Bytes>(4);
    let (label_tx, label_rx) = tokio::sync::oneshot::channel::<&'static str>();
    let event_tx_dec = event_tx.clone();
    let cmd_tx_dec = cmd_tx.clone();
    let frames_dec = Arc::clone(&frames_decoded);

    let decode_thread = std::thread::spawn(move || {
        let (mut decoder, mut backend) = match create_decoder(codec_pref) {
            Ok((dec, backend)) => {
                info!(decoder = backend.label(), "viewer H.264 decoder initialized");
                let _ = label_tx.send(backend.label());
                (dec, backend)
            }
            Err(e) => {
                warn!(error = %e, "failed to initialize requested decoder");
                let _ = label_tx.send("Unavailable");
                return;
            }
        };
        const HW_STALL_POLL_INTERVAL: Duration = Duration::from_millis(50);
        const HW_STALL_FALLBACK_TIMEOUT: Duration = Duration::from_millis(1500);

        let mut consecutive_errors: u32 = 0;
        let mut silent_packets_without_frame: u32 = 0;
        let mut stalled_hw_since: Option<Instant> = None;
        let mut decoded_any = false;
        let mut hw_pending_since: Option<Instant> = None;
        let mut last_idr_nal: Option<bytes::Bytes> = None;

        const HW_POST_FIRST_FRAME_POLL_CAP: Duration = Duration::from_millis(400);

        let is_idr_annex_b = |buf: &[u8]| -> bool {
            let mut i = 0usize;
            while i + 3 < buf.len() {
                if buf[i] == 0 && buf[i + 1] == 0 {
                    let start_len = if buf[i + 2] == 1 {
                        3
                    } else if i + 4 < buf.len() && buf[i + 2] == 0 && buf[i + 3] == 1 {
                        4
                    } else {
                        i += 1;
                        continue;
                    };
                    if i + start_len < buf.len() && (buf[i + start_len] & 0x1F) == 5 {
                        return true;
                    }
                    i += start_len;
                    continue;
                }
                i += 1;
            }
            false
        };

        let switch_to_openh264 = |reason: &str,
                                  decoder: &mut Box<dyn crate::codec::VideoDecoder>,
                                  backend: &mut CodecBackend,
                                  decoded_any: &mut bool,
                                  consecutive_errors: &mut u32,
                                  silent_packets: &mut u32,
                                  replay_nal: Option<&bytes::Bytes>| {
            warn!(
                decoder = backend.label(),
                reason,
                "hardware H.264 decoder failed to produce frames; falling back to OpenH264"
            );
            if let Ok(sw) = OpenH264Decoder::new() {
                *decoder = Box::new(sw);
                *backend = CodecBackend::OpenH264;
                *consecutive_errors = 0;
                *silent_packets = 0;
                let _ = event_tx_dec.try_send(ViewerEvent::DecoderChanged(backend.label()));
                if let Some(nal) = replay_nal
                    && let Ok(Some(bgra)) = decoder.decode(nal) {
                        *decoded_any = true;
                        frames_dec.fetch_add(1, Ordering::Relaxed);
                        let _ = event_tx_dec.try_send(ViewerEvent::Frame(bgra));
                    }
                let _ = cmd_tx_dec.try_send(ViewerCommand::SendControl(
                    ControlMsg::RequestKeyframe,
                ));
            }
        };

        loop {
            let poll_async_hw = backend != CodecBackend::OpenH264
                && (hw_pending_since.is_some()
                    || (!decoded_any && silent_packets_without_frame > 0));
            let nal = if poll_async_hw {
                match raw_nal_rx.recv_timeout(HW_STALL_POLL_INTERVAL) {
                    Ok(nal) => nal,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        // Drain asynchronously decoded output frames (e.g. Android `MediaCodec`)
                        // on static desktops and after resolution switches so tail frames never stall.
                        match decoder.poll_output() {
                            Ok(Some(bgra)) => {
                                decoded_any = true;
                                last_idr_nal = None;
                                stalled_hw_since = None;
                                hw_pending_since = None;
                                consecutive_errors = 0;
                                silent_packets_without_frame = 0;
                                frames_dec.fetch_add(1, Ordering::Relaxed);
                                let _ = event_tx_dec.try_send(ViewerEvent::Frame(bgra));
                                continue;
                            }
                            Ok(None) => {
                                if !decoded_any {
                                    let timed_out = stalled_hw_since
                                        .is_some_and(|t| t.elapsed() >= HW_STALL_FALLBACK_TIMEOUT);
                                    if codec_pref == CodecPreference::Auto && timed_out {
                                        switch_to_openh264(
                                            "stalled initial keyframe (0 frames after 1500ms)",
                                            &mut decoder,
                                            &mut backend,
                                            &mut decoded_any,
                                            &mut consecutive_errors,
                                            &mut silent_packets_without_frame,
                                            last_idr_nal.as_ref(),
                                        );
                                        stalled_hw_since = None;
                                        hw_pending_since = None;
                                        if decoded_any {
                                            last_idr_nal = None;
                                        }
                                    }
                                } else if hw_pending_since
                                    .is_some_and(|t| t.elapsed() >= HW_POST_FIRST_FRAME_POLL_CAP)
                                {
                                    hw_pending_since = None;
                                }
                                continue;
                            }
                            Err(e) => {
                                if codec_pref == CodecPreference::Auto {
                                    let reason = format!("async output poll error: {e}");
                                    switch_to_openh264(
                                        &reason,
                                        &mut decoder,
                                        &mut backend,
                                        &mut decoded_any,
                                        &mut consecutive_errors,
                                        &mut silent_packets_without_frame,
                                        last_idr_nal.as_ref(),
                                    );
                                    stalled_hw_since = None;
                                    hw_pending_since = None;
                                    if decoded_any {
                                        last_idr_nal = None;
                                    }
                                } else {
                                    warn!(error = %e, "HW decoder async output poll error");
                                    hw_pending_since = None;
                                }
                                continue;
                            }
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match raw_nal_rx.recv() {
                    Ok(nal) => nal,
                    Err(_) => break,
                }
            };

            if !decoded_any && (last_idr_nal.is_none() || is_idr_annex_b(&nal)) {
                last_idr_nal = Some(nal.clone());
            }

            match decoder.decode(&nal) {
                Ok(Some(bgra)) => {
                    decoded_any = true;
                    last_idr_nal = None;
                    stalled_hw_since = None;
                    hw_pending_since = None;
                    consecutive_errors = 0;
                    silent_packets_without_frame = 0;
                    frames_dec.fetch_add(1, Ordering::Relaxed);
                    let _ = event_tx_dec.try_send(ViewerEvent::Frame(bgra));
                }
                Ok(None) => {
                    if backend != CodecBackend::OpenH264 {
                        hw_pending_since.get_or_insert_with(Instant::now);
                    }
                    if !decoded_any {
                        stalled_hw_since.get_or_insert_with(Instant::now);
                        silent_packets_without_frame =
                            silent_packets_without_frame.saturating_add(1);
                        let stalled_long_enough = stalled_hw_since
                            .is_some_and(|t| t.elapsed() >= Duration::from_millis(300));
                        if codec_pref == CodecPreference::Auto
                            && backend != CodecBackend::OpenH264
                            && (silent_packets_without_frame >= 6
                                || (silent_packets_without_frame >= 3 && stalled_long_enough))
                        {
                            switch_to_openh264(
                                "consecutive packets produced no output frame",
                                &mut decoder,
                                &mut backend,
                                &mut decoded_any,
                                &mut consecutive_errors,
                                &mut silent_packets_without_frame,
                                last_idr_nal.as_ref(),
                            );
                            stalled_hw_since = None;
                            hw_pending_since = None;
                            if decoded_any {
                                last_idr_nal = None;
                            }
                        }
                    }
                }
                Err(e) => {
                    consecutive_errors = consecutive_errors.saturating_add(1);
                    let should_fallback = codec_pref == CodecPreference::Auto
                        && backend != CodecBackend::OpenH264
                        && ((!decoded_any && consecutive_errors >= 3) || consecutive_errors >= 6);
                    if should_fallback {
                        let reason = format!("decode error: {e}");
                        let replay = if is_idr_annex_b(&nal) {
                            Some(&nal)
                        } else {
                            last_idr_nal.as_ref().or(Some(&nal))
                        };
                        switch_to_openh264(
                            &reason,
                            &mut decoder,
                            &mut backend,
                            &mut decoded_any,
                            &mut consecutive_errors,
                            &mut silent_packets_without_frame,
                            replay,
                        );
                        stalled_hw_since = None;
                        hw_pending_since = None;
                        if decoded_any {
                            last_idr_nal = None;
                        }
                    } else {
                        warn!(error = %e, "H.264 decode error; requesting keyframe");
                        let _ = cmd_tx_dec.try_send(ViewerCommand::SendControl(
                            ControlMsg::RequestKeyframe,
                        ));
                    }
                }
            }
        }
    });

    let decoder_label = label_rx.await.unwrap_or("Unavailable");

    // Video receive task
    let bytes_in_v = Arc::clone(&bytes_in);
    let drops_v = Arc::clone(&frames_dropped);
    let cmd_for_idr = cmd_tx.clone();
    let video_task = tokio::spawn(async move {
        while let Ok(Some(frame)) = video_rx.recv().await {
            if let WireFrame::Video(vf) = frame {
                bytes_in_v.fetch_add(vf.data.len() as u64, Ordering::Relaxed);
                if raw_nal_tx.try_send(vf.data).is_err() {
                    drops_v.fetch_add(1, Ordering::Relaxed);
                    let _ = cmd_for_idr.try_send(ViewerCommand::SendControl(
                        ControlMsg::RequestKeyframe,
                    ));
                }
            }
        }
    });

    // Control + Ping + Stats + ABR + Coalesced Mouse + Background Clipboard + File Transfer loop
    let mut ping_tick = tokio::time::interval(Duration::from_secs(2));
    let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
    let mut abr_tick = tokio::time::interval(Duration::from_secs(2));
    let mut abr = AbrController::new(init_bps);
    let mut last_stats_at = Instant::now();
    let mut last_mouse_sent = Instant::now() - MOUSE_MOVE_MIN_INTERVAL;
    let (clipboard, mut clip_rx) = ClipboardWorker::spawn();
    let mut clip_open = true;
    let mut file_engine = FileTransferEngine::new();
    let mut next_transfer_id: u64 = 1;
    let mut silent_mkdir_parents: HashMap<String, usize> = HashMap::new();
    let (tunnel_ctrl_tx, mut tunnel_ctrl_rx) = mpsc::channel::<ControlMsg>(128);
    let (mut tunnel_mgr, mut tunnel_accept_rx) = ViewerTunnelManager::new(tunnel_ctrl_tx);
    let mut tunnel_ctrl_open = true;

    let reason = loop {
        if closed.load(Ordering::Acquire) {
            break "disconnected by user".to_string();
        }
        tokio::select! {
            _ = release_wake.notified() => {}
            _ = mouse_wake.notified() => {
                let elapsed = last_mouse_sent.elapsed();
                if elapsed < MOUSE_MOVE_MIN_INTERVAL {
                    tokio::time::sleep(MOUSE_MOVE_MIN_INTERVAL - elapsed).await;
                }
                let pending = latest_mouse.lock().ok().and_then(|mut g| g.take());
                if let Some((x_norm, y_norm)) = pending {
                    last_mouse_sent = Instant::now();
                    if ctrl_tx
                        .send(&WireFrame::Control(ControlMsg::MouseMove { x_norm, y_norm }))
                        .await
                        .is_err()
                    {
                        break "control send failed".to_string();
                    }
                }
            }
            _ = ping_tick.tick() => {
                if ctrl_tx.send(&WireFrame::Control(ControlMsg::Ping(now_ms()))).await.is_err() {
                    break "control channel closed".to_string();
                }
            }
            _ = stats_tick.tick() => {
                let dt = last_stats_at.elapsed().as_secs_f32().max(0.1);
                last_stats_at = Instant::now();
                let frames = frames_decoded.swap(0, Ordering::Relaxed);
                let bytes = bytes_in.swap(0, Ordering::Relaxed);
                let _ = event_tx.try_send(ViewerEvent::Stats {
                    fps: frames as f32 / dt,
                    rtt_ms: rtt_ms.load(Ordering::Relaxed),
                    kbps: ((bytes as f32 * 8.0) / 1000.0 / dt) as u32,
                });
                let tunnels = tunnel_mgr.snapshot();
                if !tunnels.is_empty() {
                    let _ = event_tx.try_send(ViewerEvent::TunnelsUpdated(tunnels));
                }
            }
            Some(conn) = tunnel_accept_rx.recv() => {
                tunnel_mgr.on_accepted(conn);
                let _ = event_tx.try_send(ViewerEvent::TunnelsUpdated(tunnel_mgr.snapshot()));
            }
            maybe_tmsg = tunnel_ctrl_rx.recv(), if tunnel_ctrl_open => {
                let Some(tmsg) = maybe_tmsg else {
                    tunnel_ctrl_open = false;
                    continue;
                };
                if ctrl_tx.send(&WireFrame::Control(tmsg)).await.is_err() {
                    break "control send failed".to_string();
                }
            }
            _ = abr_tick.tick() => {
                let dropped = frames_dropped.swap(0, Ordering::Relaxed);
                if *quality_preset == QualityPreset::AutoAbr
                    && let Some(next_bps) = abr.on_sample(rtt_ms.load(Ordering::Relaxed), dropped) {
                        let _ = ctrl_tx
                            .send(&WireFrame::Control(ControlMsg::SetQuality {
                                bitrate_bps: next_bps,
                                max_fps: 30,
                            }))
                            .await;
                    }
            }
            maybe_change = clip_rx.recv(), if clip_open => {
                let Some(change) = maybe_change else {
                    clip_open = false;
                    continue;
                };
                match change {
                    ClipboardChange::Text(text) => {
                        let _ = cmd_tx.try_send(ViewerCommand::SendControl(
                            ControlMsg::ClipboardText { text },
                        ));
                    }
                    ClipboardChange::ImagePng(png) => {
                        if cmd_tx
                            .try_send(ViewerCommand::SendControl(ControlMsg::ClipboardImage {
                                png,
                            }))
                            .is_ok()
                        {
                            let _ = event_tx.try_send(ViewerEvent::Notice(
                                "Clipboard image synced to remote".into(),
                            ));
                        }
                    }
                    ClipboardChange::Files { paths, truncated } => {
                        let batch_id = now_ms();
                        let batch_total = paths.len() as u32;
                        let purpose = FileTransferPurpose::ClipboardStage {
                            batch_id,
                            batch_total,
                        };
                        let mut send_failed = false;
                        for path in paths {
                            let mut alloc = || {
                                next_transfer_id += 1;
                                next_transfer_id
                            };
                            let (msgs, evs) = file_engine.enqueue_outgoing_path(
                                &mut alloc,
                                &path,
                                String::new(),
                                purpose,
                                FileConflictPolicy::Rename,
                                true,
                            );
                            dispatch_transfer_events(event_tx, &clipboard, evs).await;
                            for m in msgs {
                                if ctrl_tx.send(&WireFrame::Control(m)).await.is_err() {
                                    send_failed = true;
                                    break;
                                }
                            }
                            if send_failed {
                                break;
                            }
                        }
                        if send_failed {
                            break "control send failed".to_string();
                        }
                        let notice = if truncated > 0 {
                            format!(
                                "Syncing {batch_total} clipboard file(s) to remote ({truncated} skipped, max 20)..."
                            )
                        } else {
                            format!("Syncing {batch_total} clipboard file(s) to remote...")
                        };
                        let _ = event_tx.try_send(ViewerEvent::Notice(notice));
                    }
                }
            }
            Some(cmd) = cmd_rx.recv() => {
                match cmd {
                    ViewerCommand::SendControl(out_msg) => {
                        // Before sending a click or wheel event, flush any pending mouse coordinate
                        // so the click always lands at the exact latest cursor position.
                        if matches!(
                            out_msg,
                            ControlMsg::MouseButton { .. } | ControlMsg::MouseWheel { .. }
                        )
                            && let Some((x_norm, y_norm)) =
                                latest_mouse.lock().ok().and_then(|mut g| g.take())
                            {
                                last_mouse_sent = Instant::now();
                                if ctrl_tx
                                    .send(&WireFrame::Control(ControlMsg::MouseMove {
                                        x_norm,
                                        y_norm,
                                    }))
                                    .await
                                    .is_err()
                                {
                                    break "control send failed".to_string();
                                }
                            }
                        if ctrl_tx.send(&WireFrame::Control(out_msg)).await.is_err() {
                            break "control send failed".to_string();
                        }
                    }
                    ViewerCommand::SetQualityPreset(preset) => {
                        *quality_preset = preset;
                        let (bps, max_fps) = preset.target_params();
                        abr = AbrController::new(bps);
                        if ctrl_tx
                            .send(&WireFrame::Control(ControlMsg::SetQuality {
                                bitrate_bps: bps,
                                max_fps,
                            }))
                            .await
                            .is_err()
                        {
                            break "control send failed".to_string();
                        }
                    }
                    ViewerCommand::UploadPath {
                        local_path,
                        remote_dest_dir,
                        conflict,
                    } => {
                        let mut alloc = || {
                            next_transfer_id += 1;
                            next_transfer_id
                        };
                        let (msgs, evs) = file_engine.enqueue_outgoing_path(
                            &mut alloc,
                            &local_path,
                            remote_dest_dir,
                            FileTransferPurpose::DirectSave,
                            conflict,
                            true,
                        );
                        dispatch_transfer_events(event_tx, &clipboard, evs).await;
                        let mut failed = false;
                        for m in msgs {
                            if let ControlMsg::FileMkdirRequest { path } = &m {
                                record_silent_mkdir(&mut silent_mkdir_parents, path);
                            }
                            if ctrl_tx.send(&WireFrame::Control(m)).await.is_err() {
                                failed = true;
                                break;
                            }
                        }
                        if failed {
                            break "control send failed".to_string();
                        }
                    }
                    ViewerCommand::DownloadPath {
                        remote_path,
                        local_dest_dir,
                        conflict,
                    } => {
                        next_transfer_id += 1;
                        let id = next_transfer_id;
                        let display_name = remote_path
                            .rsplit(['/', '\\'])
                            .next()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&remote_path)
                            .to_string();
                        file_engine.set_download_conflict(conflict);
                        file_engine.register_download_dest_with_name(
                            id,
                            local_dest_dir,
                            display_name,
                        );
                        let req = ControlMsg::FileDownloadRequest {
                            remote_path,
                            transfer_id: id,
                        };
                        if ctrl_tx.send(&WireFrame::Control(req)).await.is_err() {
                            break "control send failed".to_string();
                        }
                    }
                    ViewerCommand::CancelTransfer(id) => {
                        let (msgs, evs) = file_engine.cancel_and_pump(id);
                        dispatch_transfer_events(event_tx, &clipboard, evs).await;
                        let mut failed = false;
                        for m in msgs {
                            if ctrl_tx.send(&WireFrame::Control(m)).await.is_err() {
                                failed = true;
                                break;
                            }
                        }
                        if failed {
                            break "control send failed".to_string();
                        }
                    }
                    ViewerCommand::AddTunnel {
                        local_port,
                        target_host,
                        target_port,
                    } => {
                        match tunnel_mgr
                            .add_rule(local_port, target_host, target_port)
                            .await
                        {
                            Ok(_) => {
                                let _ = event_tx
                                    .send(ViewerEvent::TunnelsUpdated(tunnel_mgr.snapshot()))
                                    .await;
                            }
                            Err(e) => {
                                let _ = event_tx
                                    .try_send(ViewerEvent::Notice(format!("TCP 隧道创建失败：{e}")));
                            }
                        }
                    }
                    ViewerCommand::RemoveTunnel(rule_id) => {
                        tunnel_mgr.remove_rule(rule_id);
                        let _ = event_tx
                            .send(ViewerEvent::TunnelsUpdated(tunnel_mgr.snapshot()))
                            .await;
                    }
                }
            }
            incoming = ctrl_rx.recv() => {
                match incoming {
                    Ok(Some(WireFrame::Control(msg))) => match msg {
                        ControlMsg::SessionHello {
                            width,
                            height,
                            hostname,
                            os,
                            ..
                        } => {
                            let _ = event_tx
                                .send(ViewerEvent::Connected {
                                    transport: kind,
                                    hostname,
                                    os,
                                    width,
                                    height,
                                    decoder_backend: decoder_label,
                                })
                                .await;
                        }
                        ControlMsg::DisplayList {
                            displays,
                            active_index,
                            modes,
                            is_headless,
                        } => {
                            let _ = event_tx
                                .send(ViewerEvent::Displays {
                                    displays,
                                    active_index,
                                    modes,
                                    is_headless,
                                })
                                .await;
                        }
                        ControlMsg::ResolutionChanged {
                            ok,
                            width,
                            height,
                            error,
                        } => {
                            let _ = event_tx
                                .send(ViewerEvent::ResolutionChanged {
                                    ok,
                                    width,
                                    height,
                                    error,
                                })
                                .await;
                        }
                        ControlMsg::CursorShape {
                            width,
                            height,
                            hotspot_x,
                            hotspot_y,
                            bgra,
                        } => {
                            let _ = event_tx
                                .send(ViewerEvent::CursorShape {
                                    width,
                                    height,
                                    hotspot_x,
                                    hotspot_y,
                                    bgra,
                                })
                                .await;
                        }
                        ControlMsg::CursorPos {
                            x_norm,
                            y_norm,
                            visible,
                        } => {
                            let _ = event_tx.try_send(ViewerEvent::CursorPos {
                                x_norm,
                                y_norm,
                                visible,
                            });
                        }
                        ControlMsg::ClipboardText { text } => {
                            if !clipboard.apply_text(text.clone()) {
                                let _ = event_tx.try_send(ViewerEvent::Clipboard(text));
                            }
                        }
                        ControlMsg::ClipboardImage { png } => {
                            if clipboard.apply_image_png(png) {
                                let _ = event_tx.try_send(ViewerEvent::Notice(
                                    "Clipboard image received from remote".into(),
                                ));
                            }
                        }
                        ControlMsg::FileListResponse {
                            path,
                            parent,
                            entries,
                            error,
                        } => {
                            if consume_silent_mkdir(&mut silent_mkdir_parents, &path)
                                && error.is_none()
                            {
                                continue;
                            }
                            let _ = event_tx
                                .send(ViewerEvent::FileList {
                                    path,
                                    parent,
                                    entries,
                                    error,
                                })
                                .await;
                        }
                        msg @ (ControlMsg::FileTransferStart { .. }
                        | ControlMsg::FileTransferChunk { .. }
                        | ControlMsg::FileTransferAck { .. }
                        | ControlMsg::FileTransferFinish { .. }
                        | ControlMsg::FileTransferCancel { .. }) => {
                            let (replies, evs) = file_engine.handle_message(msg);
                            dispatch_transfer_events(event_tx, &clipboard, evs).await;
                            let mut failed = false;
                            for r in replies {
                                if ctrl_tx.send(&WireFrame::Control(r)).await.is_err() {
                                    failed = true;
                                    break;
                                }
                            }
                            if failed {
                                break "control send failed".to_string();
                            }
                        }
                        ControlMsg::TerminalOutput { id, data } => {
                            let _ = event_tx.send(ViewerEvent::TerminalOutput { id, data }).await;
                        }
                        ControlMsg::TerminalClosed {
                            id,
                            exit_code,
                            error,
                        } => {
                            let _ = event_tx
                                .send(ViewerEvent::TerminalClosed {
                                    id,
                                    exit_code,
                                    error,
                                })
                                .await;
                        }
                        msg @ (ControlMsg::TunnelOpened { .. }
                        | ControlMsg::TunnelData { .. }
                        | ControlMsg::TunnelClose { .. }) => {
                            if let Some(err) = tunnel_mgr.handle_remote_msg(msg) {
                                let _ = event_tx
                                    .try_send(ViewerEvent::Notice(format!("TCP 隧道错误：{err}")));
                            }
                        }
                        ControlMsg::Pong(sent_ms) => {
                            let rtt = now_ms().saturating_sub(sent_ms);
                            rtt_ms.store(rtt, Ordering::Relaxed);
                        }
                        ControlMsg::HostNotice { message } => {
                            let _ = event_tx.try_send(ViewerEvent::Notice(message));
                        }
                        _ => {}
                    },
                    Ok(Some(_)) => {}
                    Ok(None) => break "remote closed connection".to_string(),
                    Err(e) => break format!("connection error: {e}"),
                }
            }
        }
        // Drain fallback release events strictly after `cmd_rx` empties so releases never
        // overtake an earlier key-down / mouse-down already queued in `cmd_rx`.
        if cmd_rx.is_empty() {
            let releases: Vec<ControlMsg> = pending_releases
                .lock()
                .ok()
                .map(|mut q| q.drain(..).collect())
                .unwrap_or_default();
            let mut failed = false;
            for msg in releases {
                if ctrl_tx.send(&WireFrame::Control(msg)).await.is_err() {
                    failed = true;
                    break;
                }
            }
            if failed {
                break "control send failed".to_string();
            }
        }
    };

    if let Ok(mut q) = pending_releases.lock() {
        q.clear();
    }
    ctrl_tx.close().await;
    video_task.abort();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = decode_thread.join();
    })
    .await;
    reason
}

async fn dispatch_transfer_events(
    event_tx: &mpsc::Sender<ViewerEvent>,
    clipboard: &ClipboardWorker,
    events: Vec<TransferEvent>,
) {
    for ev in events {
        match ev {
            TransferEvent::Progress {
                id,
                name,
                done_bytes,
                total_bytes,
                is_upload,
            } => {
                let _ = event_tx.try_send(ViewerEvent::TransferProgress {
                    id,
                    name,
                    done_bytes,
                    total_bytes,
                    is_upload,
                });
            }
            TransferEvent::Completed {
                id,
                name,
                saved_path,
                is_upload,
            } => {
                let detail = match saved_path {
                    Some(p) => format!("Saved to {}", p.display()),
                    None => "Transfer complete".to_string(),
                };
                let _ = event_tx
                    .send(ViewerEvent::TransferFinished {
                        id,
                        name,
                        ok: true,
                        detail,
                        is_upload,
                    })
                    .await;
            }
            TransferEvent::Failed {
                id,
                name,
                error,
                is_upload,
            } => {
                let _ = event_tx
                    .send(ViewerEvent::TransferFinished {
                        id,
                        name,
                        ok: false,
                        detail: error,
                        is_upload,
                    })
                    .await;
            }
            TransferEvent::ClipboardFilesReady(paths) => {
                let count = paths.len();
                clipboard.apply_files(paths);
                let _ = event_tx.try_send(ViewerEvent::Notice(format!(
                    "{count} clipboard file(s) ready to paste (Ctrl+V)"
                )));
            }
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn normalize_remote_parent_key(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" || trimmed == "\\" {
        return "/".to_string();
    }
    trimmed.trim_end_matches(['/', '\\']).to_string()
}

fn remote_parent_of(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    if let Some((parent, _)) = trimmed.rsplit_once(['/', '\\']) {
        if parent.is_empty() {
            "/".to_string()
        } else {
            parent.to_string()
        }
    } else {
        "/".to_string()
    }
}

fn record_silent_mkdir(pending: &mut HashMap<String, usize>, dir_path: &str) {
    let key = normalize_remote_parent_key(&remote_parent_of(dir_path));
    *pending.entry(key).or_insert(0) += 1;
}

fn consume_silent_mkdir(pending: &mut HashMap<String, usize>, response_path: &str) -> bool {
    let key = normalize_remote_parent_key(response_path);
    if let Some(count) = pending.get_mut(&key)
        && *count > 0 {
            *count -= 1;
            if *count == 0 {
                pending.remove(&key);
            }
            return true;
        }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abr_controller_steps_down_on_congestion_and_recovers_cleanly() {
        let mut abr = AbrController::new(4_000_000);
        let lowered = abr.on_sample(180, 1).expect("should drop on high RTT + drop");
        assert!(lowered < 4_000_000);
        assert!(lowered >= AbrController::MIN_BPS);

        // 3 consecutive low-RTT drop-free intervals ramp bitrate back up.
        assert!(abr.on_sample(20, 0).is_none());
        assert!(abr.on_sample(20, 0).is_none());
        let raised = abr.on_sample(20, 0).expect("should ramp up after 3 clean intervals");
        assert!(raised > lowered);
    }

    #[test]
    fn viewer_handle_preserves_release_events_when_cmd_queue_is_full() {
        use relaydesk_proto::UnifiedKeyCode;
        let (cmd_tx, _cmd_rx) = mpsc::channel::<ViewerCommand>(1);
        let pending_releases = Arc::new(Mutex::new(VecDeque::new()));
        let handle = ViewerHandle {
            cmd_tx: cmd_tx.clone(),
            latest_mouse: Arc::new(Mutex::new(None)),
            mouse_wake: Arc::new(Notify::new()),
            pending_releases: Arc::clone(&pending_releases),
            release_wake: Arc::new(Notify::new()),
            closed: Arc::new(AtomicBool::new(false)),
            auto_reconnect: Arc::new(AtomicBool::new(false)),
            reconnect_wake: Arc::new(Notify::new()),
        };
        // Fill cmd_tx so subsequent sends hit TrySendError::Full.
        handle.send_control(ControlMsg::RequestKeyframe);
        // Oversized ClipboardText is dropped safely before enqueueing.
        handle.send_control(ControlMsg::ClipboardText {
            text: "x".repeat(crate::clipboard::MAX_CLIPBOARD_TEXT_BYTES + 1),
        });
        // Key down is dropped while full; key up is preserved once (deduplicated).
        handle.send_control(ControlMsg::KeyEvent {
            code: UnifiedKeyCode::ShiftLeft,
            down: true,
        });
        handle.send_control(ControlMsg::KeyEvent {
            code: UnifiedKeyCode::ShiftLeft,
            down: false,
        });
        handle.send_control(ControlMsg::KeyEvent {
            code: UnifiedKeyCode::ShiftLeft,
            down: false,
        });
        let q = pending_releases.lock().unwrap();
        assert_eq!(q.len(), 1);
        assert_eq!(
            q[0],
            ControlMsg::KeyEvent {
                code: UnifiedKeyCode::ShiftLeft,
                down: false,
            }
        );
    }

    #[test]
    fn silent_mkdir_suppresses_only_matching_parent_responses() {
        let mut pending = HashMap::new();
        record_silent_mkdir(&mut pending, "/home/u/proj/empty");
        record_silent_mkdir(&mut pending, "/home/u/proj/empty2");
        assert!(!consume_silent_mkdir(&mut pending, "/home/u"));
        assert!(consume_silent_mkdir(&mut pending, "/home/u/proj/"));
        assert!(consume_silent_mkdir(&mut pending, "/home/u/proj"));
        assert!(!consume_silent_mkdir(&mut pending, "/home/u/proj"));
        assert!(pending.is_empty());

        record_silent_mkdir(&mut pending, r"C:\work\proj\sub");
        assert!(consume_silent_mkdir(&mut pending, r"C:\work\proj"));
        assert!(!consume_silent_mkdir(&mut pending, r"C:\work\proj"));
    }

    #[test]
    fn new_press_clears_stale_pending_release_for_same_key_or_button() {
        use relaydesk_proto::{MouseButton, UnifiedKeyCode};
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<ViewerCommand>(1);
        let pending_releases = Arc::new(Mutex::new(VecDeque::new()));
        let handle = ViewerHandle {
            cmd_tx,
            latest_mouse: Arc::new(Mutex::new(None)),
            mouse_wake: Arc::new(Notify::new()),
            pending_releases: Arc::clone(&pending_releases),
            release_wake: Arc::new(Notify::new()),
            closed: Arc::new(AtomicBool::new(false)),
            auto_reconnect: Arc::new(AtomicBool::new(false)),
            reconnect_wake: Arc::new(Notify::new()),
        };

        handle.send_control(ControlMsg::RequestKeyframe);
        // Queue stale releases for KeyA and Left while cmd_tx is full.
        handle.send_control(ControlMsg::KeyEvent {
            code: UnifiedKeyCode::KeyA,
            down: false,
        });
        handle.send_control(ControlMsg::MouseButton {
            button: MouseButton::Left,
            down: false,
        });
        assert_eq!(pending_releases.lock().unwrap().len(), 2);

        // Drain 1 slot and enqueue a new KeyA press -> stale KeyA release must be cleared,
        // while unrelated MouseButton::Left release stays intact.
        let _ = cmd_rx.try_recv();
        handle.send_control(ControlMsg::KeyEvent {
            code: UnifiedKeyCode::KeyA,
            down: true,
        });
        let q = pending_releases.lock().unwrap();
        assert_eq!(q.len(), 1);
        assert_eq!(
            q[0],
            ControlMsg::MouseButton {
                button: MouseButton::Left,
                down: false,
            }
        );
    }
}
