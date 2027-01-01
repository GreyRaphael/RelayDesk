use crate::clipboard::{
    ClipboardChange, ClipboardWorker, MAX_CLIPBOARD_TEXT_BYTES, is_clipboard_text_within_limit,
};
use crate::now_ms;
use crate::codec::{
    BgraFrame, CodecBackend, CodecPreference, VideoCodec, VideoCodecPreference, VideoDecoder,
    create_decoder_for, supported_viewer_codecs,
};
use crate::file_transfer::{FileTransferEngine, TransferEvent, next_clipboard_batch_id};
use crate::transport::{
    DualSessionTransport, FrameSender, TransportKind,
    api_client::RelayApiClient,
    lan::{DirectConnectError, connect_direct_lan},
    ws_client::{ServerEndpoint, connect_relay_session},
};
use crate::tunnel::{TunnelRuleInfo, ViewerTunnelManager};
use anyhow::Result;
use relaydesk_proto::{
    ControlMsg, DisplayInfo, DisplayResolution, FileConflictPolicy, FileEntry, FileTransferPurpose,
    PROTOCOL_VERSION, WireFrame,
};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc};
use tracing::{info, warn};

/// Head-start window given to direct LAN TCP probing before racing WSS relay in parallel.
/// Real LAN peers complete in ~1–25 ms and never touch the relay (and `lan_fut` keeps racing
/// with `biased;` priority up to `LAN_PROBE_TIMEOUT`); off-LAN mobile peers avoid burning
/// extra RTTs idling on silent private-IP drops.
const LAN_HEAD_START: Duration = Duration::from_millis(35);
const LAN_PROBE_TIMEOUT: Duration = Duration::from_millis(400);
/// Video decode queue capacity between `video_task` and the blocking H.264 decode thread.
/// Sized to absorb a burst of ~15-25 tiny P-frames arriving immediately behind a large IDR
/// frame over WSS without false drops or RequestKeyframe storms.
const VIDEO_DECODE_QUEUE_CAP: usize = 32;
/// Minimum interval between overflow-triggered `RequestKeyframe` messages sent by the viewer.
const VIEWER_OVERFLOW_IDR_COOLDOWN: Duration = Duration::from_secs(2);
/// Minimum spacing between coalesced `MouseMove` wire packets (~125 Hz cap).
/// Mouse clicks always flush any pending coordinate immediately before the click.
const MOUSE_MOVE_MIN_INTERVAL: Duration = Duration::from_millis(8);

/// Viewer video quality preset (sent to host via `ControlMsg::SetQuality`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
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

    /// Transport-aware target `(bitrate_bps, max_fps)` so `AutoAbr` starts conservatively over
    /// WSS relay links while keeping LAN direct and manual presets unchanged.
    pub const fn target_params_for(self, kind: TransportKind) -> (u32, u8) {
        match (self, kind) {
            (Self::AutoAbr, TransportKind::RelayWss) => (AbrController::RELAY_INIT_BPS, 30),
            _ => self.target_params(),
        }
    }
}

/// Relative-RTT + drop-aware Adaptive Bitrate (ABR) controller.
/// Tracks a sliding baseline RTT (`base_rtt`) so mobile relay links with steady 60–100 ms
/// latency still recover bitrate cleanly after transient jitter instead of staying trapped.
#[derive(Debug, Clone)]
pub struct AbrController {
    current_bps: u32,
    max_bps: u32,
    clean_intervals: u32,
    rtt_window: VecDeque<u64>,
}

impl Default for AbrController {
    fn default() -> Self {
        Self::new(3_500_000)
    }
}

impl AbrController {
    pub const MIN_BPS: u32 = 1_000_000;
    pub const MAX_BPS: u32 = 8_000_000;
    pub const RELAY_INIT_BPS: u32 = 2_000_000;
    pub const RELAY_MAX_BPS: u32 = 4_000_000;
    const RTT_WINDOW_SAMPLES: usize = 15;

    pub fn new(initial_bps: u32) -> Self {
        Self::with_max_bps(initial_bps, Self::MAX_BPS)
    }

    pub fn with_max_bps(initial_bps: u32, max_bps: u32) -> Self {
        let ceiling = max_bps.clamp(Self::MIN_BPS, Self::MAX_BPS);
        Self {
            current_bps: initial_bps.clamp(Self::MIN_BPS, ceiling),
            max_bps: ceiling,
            clean_intervals: 0,
            rtt_window: VecDeque::with_capacity(Self::RTT_WINDOW_SAMPLES),
        }
    }

    pub fn for_transport(kind: TransportKind, initial_bps: u32) -> Self {
        match kind {
            TransportKind::RelayWss => Self::with_max_bps(initial_bps, Self::RELAY_MAX_BPS),
            TransportKind::LanDirect => Self::with_max_bps(initial_bps, Self::MAX_BPS),
        }
    }

    pub fn current_bps(&self) -> u32 {
        self.current_bps
    }

    /// Feed a 2-second telemetry sample; returns `Some(new_bps)` when target bitrate should change.
    pub fn on_sample(&mut self, rtt_ms: u64, dropped_frames: u64) -> Option<u32> {
        self.on_sample_with_activity(rtt_ms, dropped_frames, true)
    }

    /// Activity-aware 2-second ABR update: only ramps bitrate upward when `video_active` is true
    /// (frames actually arrived over the video channel) so low Ctrl-channel RTT never inflates
    /// target bitrate during static idle periods or video-channel stalls.
    pub fn on_sample_with_activity(
        &mut self,
        rtt_ms: u64,
        dropped_frames: u64,
        video_active: bool,
    ) -> Option<u32> {
        // Skip pre-Pong ticks (`rtt_ms == 0` with zero drops) so baseline RTT is never poisoned.
        if rtt_ms == 0 && dropped_frames == 0 {
            return None;
        }
        if rtt_ms > 0 {
            if self.rtt_window.len() >= Self::RTT_WINDOW_SAMPLES {
                self.rtt_window.pop_front();
            }
            self.rtt_window.push_back(rtt_ms);
        }
        let base_rtt = self.rtt_window.iter().copied().min().unwrap_or(rtt_ms);
        let inflation = rtt_ms.saturating_sub(base_rtt);

        let prev = self.current_bps;
        if dropped_frames > 0 || inflation >= 100 || rtt_ms >= 260 {
            self.clean_intervals = 0;
            let next = ((self.current_bps as f64) * 0.75).round() as u32;
            self.current_bps = next.clamp(Self::MIN_BPS, self.max_bps);
        } else if inflation >= 50 || rtt_ms >= 180 {
            self.clean_intervals = 0;
            let next = ((self.current_bps as f64) * 0.90).round() as u32;
            self.current_bps = next.clamp(Self::MIN_BPS, self.max_bps);
        } else if video_active && inflation < 30 && rtt_ms < 180 {
            self.clean_intervals += 1;
            if self.clean_intervals >= 2 {
                self.clean_intervals = 0;
                let step = (((self.current_bps as f64) * 0.20).round() as u32).max(500_000);
                let next = self.current_bps.saturating_add(step);
                self.current_bps = next.clamp(Self::MIN_BPS, self.max_bps);
            }
        } else {
            self.clean_intervals = 0;
        }
        (self.current_bps.abs_diff(prev) >= 200_000).then_some(self.current_bps)
    }
}

/// Detects post-input video stalls (for example a congested or legacy relay server silently
/// waiting for the next natural IDR) and triggers a cooldown-throttled `RequestKeyframe`.
struct VideoStallWatchdog {
    /// `(first_unacked_input_at, rx_frame_count_at_input)`
    pending_input: Option<(Instant, u64)>,
    last_recovery_at: Option<Instant>,
}

impl VideoStallWatchdog {
    const STALL_TIMEOUT: Duration = Duration::from_millis(1200);
    const RECOVERY_COOLDOWN: Duration = Duration::from_secs(3);

    fn new() -> Self {
        Self {
            pending_input: None,
            last_recovery_at: None,
        }
    }

    fn on_active_input(&mut self, now: Instant, rx_frames: u64) {
        match self.pending_input {
            // Still zero frames arrived since the first input: keep the original timestamp so
            // continuous scrolling triggers recovery at 1.2s rather than resetting forever.
            Some((_, recorded_rx)) if recorded_rx == rx_frames => {}
            _ => {
                self.pending_input = Some((now, rx_frames));
            }
        }
    }

    fn reset(&mut self) {
        self.pending_input = None;
    }

    fn poll_recovery(&mut self, now: Instant, rx_frames: u64) -> bool {
        let Some((since, recorded_rx)) = self.pending_input else {
            return false;
        };
        if rx_frames != recorded_rx {
            self.pending_input = None;
            return false;
        }
        if now.saturating_duration_since(since) < Self::STALL_TIMEOUT {
            return false;
        }
        if self
            .last_recovery_at
            .is_some_and(|t| now.saturating_duration_since(t) < Self::RECOVERY_COOLDOWN)
        {
            return false;
        }
        self.pending_input = None;
        self.last_recovery_at = Some(now);
        true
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
        video_codec: VideoCodec,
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
    VideoCodecChanged(VideoCodec),
    CodecFallback(String),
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
    reconnect_wake: Arc<Notify>,
}

struct ViewerDriverChannels {
    event_tx: mpsc::Sender<ViewerEvent>,
    cmd_tx: mpsc::Sender<ViewerCommand>,
    latest_mouse: Arc<Mutex<Option<(f32, f32)>>>,
    mouse_wake: Arc<Notify>,
    pending_releases: Arc<Mutex<VecDeque<ControlMsg>>>,
    release_wake: Arc<Notify>,
    closed: Arc<AtomicBool>,
    reconnect_wake: Arc<Notify>,
}

impl ViewerDriverChannels {
    fn pair() -> (
        ViewerHandle,
        mpsc::Receiver<ViewerEvent>,
        mpsc::Receiver<ViewerCommand>,
        Self,
    ) {
        let (event_tx, event_rx) = mpsc::channel::<ViewerEvent>(64);
        let (cmd_tx, cmd_rx) = mpsc::channel::<ViewerCommand>(256);
        let latest_mouse = Arc::new(Mutex::new(None));
        let mouse_wake = Arc::new(Notify::new());
        let pending_releases = Arc::new(Mutex::new(VecDeque::new()));
        let release_wake = Arc::new(Notify::new());
        let closed = Arc::new(AtomicBool::new(false));
        let reconnect_wake = Arc::new(Notify::new());
        let handle = ViewerHandle {
            cmd_tx: cmd_tx.clone(),
            latest_mouse: Arc::clone(&latest_mouse),
            mouse_wake: Arc::clone(&mouse_wake),
            pending_releases: Arc::clone(&pending_releases),
            release_wake: Arc::clone(&release_wake),
            closed: Arc::clone(&closed),
            reconnect_wake: Arc::clone(&reconnect_wake),
        };
        let channels = Self {
            event_tx,
            cmd_tx,
            latest_mouse,
            mouse_wake,
            pending_releases,
            release_wake,
            closed,
            reconnect_wake,
        };
        (handle, event_rx, cmd_rx, channels)
    }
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
        Self::prepare_managed_with_quality(target, codec_pref, QualityPreset::AutoAbr)
    }

    /// Like [`Self::prepare_managed`], initialized with an explicit default [`QualityPreset`].
    pub fn prepare_managed_with_quality(
        target: ConnectTarget,
        codec_pref: CodecPreference,
        initial_quality: QualityPreset,
    ) -> (
        ViewerHandle,
        mpsc::Receiver<ViewerEvent>,
        impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        Self::prepare_managed_with_options(
            target,
            codec_pref,
            VideoCodecPreference::Auto,
            initial_quality,
        )
    }

    /// Like [`Self::prepare_managed_with_quality`], with an explicit global [`VideoCodecPreference`].
    pub fn prepare_managed_with_options(
        target: ConnectTarget,
        codec_pref: CodecPreference,
        video_codec_pref: VideoCodecPreference,
        initial_quality: QualityPreset,
    ) -> (
        ViewerHandle,
        mpsc::Receiver<ViewerEvent>,
        impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        let (handle, event_rx, mut cmd_rx, channels) = ViewerDriverChannels::pair();

        let driver = async move {
            let mut quality_preset = initial_quality;
            let mut attempt: u32 = 0;

            loop {
                if channels.closed.load(Ordering::Acquire) {
                    let _ = channels
                        .event_tx
                        .send(ViewerEvent::Disconnected("disconnected by user".into()))
                        .await;
                    break;
                }

                let viewer_codecs = supported_viewer_codecs(codec_pref, video_codec_pref);
                let preferred_codec = viewer_codecs
                    .first()
                    .copied()
                    .unwrap_or(VideoCodec::H264);

                // Pre-create the OS video decoder (Android MediaCodec / Windows MF / Linux VA-API)
                // in parallel with network handshakes so decoder init is hidden behind connect RTT.
                let prewarmed_decoder = PrewarmedDecoder::spawn(preferred_codec, codec_pref);
                let connect_res = connect_target(&target, &viewer_codecs).await;
                let (disconnect_reason, fatal_rejection) = match connect_res {
                    Ok(transport) => {
                        attempt = 0;
                        let exit = run_viewer_transport(
                            transport,
                            codec_pref,
                            viewer_codecs,
                            Some(prewarmed_decoder),
                            &channels,
                            &mut cmd_rx,
                            &mut quality_preset,
                        )
                        .await;
                        (exit.reason, exit.fatal)
                    }
                    Err(e) => {
                        drop(prewarmed_decoder);
                        if let Some(rejected) = e.downcast_ref::<DirectConnectError>() {
                            (rejected.to_string(), true)
                        } else {
                            (format!("connect failed: {e}"), false)
                        }
                    }
                };

                if fatal_rejection || channels.closed.load(Ordering::Acquire) {
                    let _ = channels
                        .event_tx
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
                let _ = channels
                    .event_tx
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
                        _ = channels.reconnect_wake.notified() => break,
                        Some(cmd) = cmd_rx.recv() => {
                            if let ViewerCommand::SetQualityPreset(p) = cmd {
                                quality_preset = p;
                            }
                        }
                    }
                    if channels.closed.load(Ordering::Acquire) {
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

    /// Establish a single-shot session to `target` without automatic reconnect.
    pub async fn connect_once(
        target: ConnectTarget,
        codec_pref: CodecPreference,
    ) -> Result<(ViewerHandle, mpsc::Receiver<ViewerEvent>)> {
        let viewer_codecs = supported_viewer_codecs(codec_pref, VideoCodecPreference::Auto);
        let preferred_codec = viewer_codecs
            .first()
            .copied()
            .unwrap_or(VideoCodec::H264);
        let prewarmed_decoder = PrewarmedDecoder::spawn(preferred_codec, codec_pref);
        let transport = connect_target(&target, &viewer_codecs).await?;
        Ok(Self::start_with_transport_and_decoder(
            transport,
            codec_pref,
            viewer_codecs,
            Some(prewarmed_decoder),
        ))
    }

    pub fn start_with_transport_and_codec(
        transport: DualSessionTransport,
        codec_pref: CodecPreference,
    ) -> (ViewerHandle, mpsc::Receiver<ViewerEvent>) {
        let viewer_codecs = supported_viewer_codecs(codec_pref, VideoCodecPreference::Auto);
        Self::start_with_transport_and_decoder(transport, codec_pref, viewer_codecs, None)
    }

    fn start_with_transport_and_decoder(
        transport: DualSessionTransport,
        codec_pref: CodecPreference,
        viewer_codecs: Vec<VideoCodec>,
        prewarmed_decoder: Option<PrewarmedDecoder>,
    ) -> (ViewerHandle, mpsc::Receiver<ViewerEvent>) {
        let (handle, event_rx, mut cmd_rx, channels) = ViewerDriverChannels::pair();

        tokio::spawn(async move {
            let mut preset = QualityPreset::AutoAbr;
            let exit = run_viewer_transport(
                transport,
                codec_pref,
                viewer_codecs,
                prewarmed_decoder,
                &channels,
                &mut cmd_rx,
                &mut preset,
            )
            .await;
            channels.closed.store(true, Ordering::Release);
            let _ = channels
                .event_tx
                .send(ViewerEvent::Disconnected(exit.reason))
                .await;
        });

        (handle, event_rx)
    }
}

async fn connect_target(
    target: &ConnectTarget,
    viewer_codecs: &[VideoCodec],
) -> Result<DualSessionTransport> {
    match target {
        ConnectTarget::Relay {
            endpoint,
            auth_token,
            target_device_id,
        } => {
            let api = RelayApiClient::new(endpoint.clone())?;
            connect_relay_or_lan(&api, auth_token, target_device_id, viewer_codecs).await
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

async fn race_lan_and_relay<T, FLan, FRelay, RelayFut>(
    lan_fut: FLan,
    start_relay: FRelay,
    lan_head_start: Duration,
) -> Result<T>
where
    FLan: std::future::Future<Output = Result<T>>,
    FRelay: FnOnce() -> RelayFut,
    RelayFut: std::future::Future<Output = Result<T>>,
{
    tokio::pin!(lan_fut);
    if !lan_head_start.is_zero() {
        match tokio::time::timeout(lan_head_start, &mut lan_fut).await {
            Ok(Ok(lan_t)) => return Ok(lan_t),
            Ok(Err(_)) => return start_relay().await,
            Err(_) => {}
        }
    }

    let relay_fut = start_relay();
    tokio::pin!(relay_fut);
    tokio::select! {
        biased;
        lan_res = &mut lan_fut => match lan_res {
            Ok(lan_t) => Ok(lan_t),
            Err(_) => relay_fut.await,
        },
        relay_res = &mut relay_fut => match relay_res {
            Ok(relay_t) => Ok(relay_t),
            Err(relay_err) => match lan_fut.await {
                Ok(lan_t) => Ok(lan_t),
                Err(_) => Err(relay_err),
            },
        },
    }
}

async fn connect_relay_or_lan(
    api: &RelayApiClient,
    auth_token: &str,
    target_device_id: &str,
    viewer_codecs: &[VideoCodec],
) -> Result<DualSessionTransport> {
    let session = api
        .create_session_with_codecs(auth_token, target_device_id, viewer_codecs.to_vec())
        .await?;
    if let Some(port) = session
        .target_direct_port
        .filter(|_| !session.target_lan_addrs.is_empty())
    {
        // Only grant the 35 ms LAN head-start when a local interface shares an IPv4 subnet
        // with the target; otherwise race WSS and LAN simultaneously at t = 0 ms.
        let head_start = if crate::transport::lan::has_matching_local_subnet(&session.target_lan_addrs) {
            LAN_HEAD_START
        } else {
            Duration::ZERO
        };
        let transport = race_lan_and_relay(
            connect_direct_lan(
                &session.target_lan_addrs,
                port,
                &session.session_token,
                LAN_PROBE_TIMEOUT,
            ),
            || {
                connect_relay_session(
                    api.endpoint(),
                    &session.session_id,
                    &session.session_token,
                    "viewer",
                )
            },
            head_start,
        )
        .await?;
        match transport.kind {
            TransportKind::LanDirect => {
                info!(%target_device_id, "viewer connected via LAN direct");
            }
            TransportKind::RelayWss => {
                info!(%target_device_id, "viewer connected via WSS relay");
            }
        }
        Ok(transport)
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

fn is_idr_annex_b(buf: &[u8]) -> bool {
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
}

struct EncodedVideoInput {
    codec: VideoCodec,
    width: u32,
    height: u32,
    keyframe: bool,
    data: bytes::Bytes,
}

enum DecodeWorkItem {
    PrepareCodec(VideoCodec),
    Packet(EncodedVideoInput),
}

/// Stateful H.264 / H.265 decode worker managing asynchronous HW decoders (e.g. Android MediaCodec),
/// dynamic codec switching, steady-state `poll_output()` draining, and transparent fallback.
struct VideoDecodeWorker {
    decoder: Box<dyn VideoDecoder>,
    active_codec: VideoCodec,
    backend: CodecBackend,
    codec_pref: CodecPreference,
    consecutive_errors: u32,
    silent_packets_without_frame: u32,
    stalled_hw_since: Option<Instant>,
    decoded_any: bool,
    hw_pending_since: Option<Instant>,
    last_idr_nal: Option<bytes::Bytes>,
    h265_fallback_requested: bool,
    poll_interval: Duration,
    stall_fallback_timeout: Duration,
    silent_grace: Duration,
    post_first_poll_cap: Duration,
}

impl VideoDecodeWorker {
    fn new(
        decoder: Box<dyn VideoDecoder>,
        active_codec: VideoCodec,
        backend: CodecBackend,
        codec_pref: CodecPreference,
    ) -> Self {
        Self {
            decoder,
            active_codec,
            backend,
            codec_pref,
            consecutive_errors: 0,
            silent_packets_without_frame: 0,
            stalled_hw_since: None,
            decoded_any: false,
            hw_pending_since: None,
            last_idr_nal: None,
            h265_fallback_requested: false,
            poll_interval: Duration::from_millis(10),
            stall_fallback_timeout: Duration::from_millis(1500),
            silent_grace: Duration::from_millis(600),
            post_first_poll_cap: Duration::from_millis(400),
        }
    }

    fn needs_async_poll(&self) -> bool {
        !self.backend.is_software()
            && (self.hw_pending_since.is_some()
                || (!self.decoded_any && self.silent_packets_without_frame > 0))
    }

    fn emit_frame(
        &mut self,
        bgra: BgraFrame,
        event_tx: &mpsc::Sender<ViewerEvent>,
        frames_decoded: &AtomicU64,
    ) {
        self.decoded_any = true;
        self.last_idr_nal = None;
        self.stalled_hw_since = None;
        self.hw_pending_since = None;
        self.consecutive_errors = 0;
        self.silent_packets_without_frame = 0;
        frames_decoded.fetch_add(1, Ordering::Relaxed);
        let _ = event_tx.try_send(ViewerEvent::Frame(bgra));
    }

    fn fallback_from_h265_to_h264(
        &mut self,
        reason: &str,
        event_tx: &mpsc::Sender<ViewerEvent>,
        cmd_tx: &mpsc::Sender<ViewerCommand>,
    ) {
        warn!(
            decoder = self.backend.label(),
            reason,
            "hardware H.265 decoder failed; requesting host switch to H.264"
        );
        self.h265_fallback_requested = true;
        if let Ok((dec, backend)) = create_decoder_for(VideoCodec::H264, self.codec_pref) {
            self.decoder = dec;
            self.active_codec = VideoCodec::H264;
            self.backend = backend;
            self.decoded_any = false;
            self.last_idr_nal = None;
            self.consecutive_errors = 0;
            self.silent_packets_without_frame = 0;
            self.stalled_hw_since = None;
            self.hw_pending_since = None;
            let _ = event_tx.try_send(ViewerEvent::VideoCodecChanged(VideoCodec::H264));
            let _ = event_tx.try_send(ViewerEvent::DecoderChanged(self.backend.label()));
            let _ = event_tx.try_send(ViewerEvent::CodecFallback(format!(
                "H.265 -> H.264 [{}] ({reason})",
                self.backend.label()
            )));
        }
        let _ = cmd_tx.try_send(ViewerCommand::SendControl(ControlMsg::SwitchVideoCodec {
            codec: VideoCodec::H264,
        }));
    }

    fn switch_to_software_decoder(
        &mut self,
        reason: &str,
        replay_nal: Option<bytes::Bytes>,
        event_tx: &mpsc::Sender<ViewerEvent>,
        cmd_tx: &mpsc::Sender<ViewerCommand>,
        frames_decoded: &AtomicU64,
    ) {
        #[cfg(target_os = "windows")]
        {
            if self.backend.is_software() {
                if self.active_codec == VideoCodec::H265 {
                    self.fallback_from_h265_to_h264(reason, event_tx, cmd_tx);
                }
                return;
            }
            match create_decoder_for(self.active_codec, CodecPreference::SoftwareOnly) {
                Ok((sw_dec, sw_backend)) => {
                    let prev_backend = self.backend;
                    warn!(
                        codec = self.active_codec.label(),
                        decoder = prev_backend.label(),
                        fallback = sw_backend.label(),
                        reason,
                        "hardware decoder failed to produce frames; switching to FFmpeg software fallback"
                    );
                    self.decoder = sw_dec;
                    self.backend = sw_backend;
                    self.consecutive_errors = 0;
                    self.silent_packets_without_frame = 0;
                    self.stalled_hw_since = None;
                    self.hw_pending_since = None;
                    let _ = event_tx.try_send(ViewerEvent::DecoderChanged(self.backend.label()));
                    if let Some(nal) = replay_nal
                        && let Ok(Some(bgra)) = self.decoder.decode(&nal)
                    {
                        self.emit_frame(bgra, event_tx, frames_decoded);
                    }
                    let _ = event_tx.try_send(ViewerEvent::CodecFallback(format!(
                        "{} {} -> {} ({reason})",
                        self.active_codec.label(),
                        prev_backend.label(),
                        sw_backend.label()
                    )));
                    let _ =
                        cmd_tx.try_send(ViewerCommand::SendControl(ControlMsg::RequestKeyframe));
                }
                Err(e) => {
                    warn!(
                        codec = self.active_codec.label(),
                        error = %e,
                        "FFmpeg software decoder fallback failed"
                    );
                    if self.active_codec == VideoCodec::H265 {
                        self.fallback_from_h265_to_h264(reason, event_tx, cmd_tx);
                    }
                }
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            if self.active_codec == VideoCodec::H265 {
                self.fallback_from_h265_to_h264(reason, event_tx, cmd_tx);
                return;
            }
            let next = crate::codec::create_software_h264_decoder();
            if let Ok((sw_dec, sw_backend)) = next {
                let prev_backend = self.backend;
                warn!(
                    decoder = prev_backend.label(),
                    fallback = sw_backend.label(),
                    reason,
                    "H.264 decoder failed to produce frames; switching to software fallback"
                );
                self.decoder = sw_dec;
                self.active_codec = VideoCodec::H264;
                self.backend = sw_backend;
                self.consecutive_errors = 0;
                self.silent_packets_without_frame = 0;
                self.stalled_hw_since = None;
                self.hw_pending_since = None;
                let _ = event_tx.try_send(ViewerEvent::DecoderChanged(self.backend.label()));
                if let Some(nal) = replay_nal
                    && let Ok(Some(bgra)) = self.decoder.decode(&nal)
                {
                    self.emit_frame(bgra, event_tx, frames_decoded);
                }
                let _ = event_tx.try_send(ViewerEvent::CodecFallback(format!(
                    "{} {} -> {} ({reason})",
                    self.active_codec.label(),
                    prev_backend.label(),
                    sw_backend.label()
                )));
                let _ = cmd_tx.try_send(ViewerCommand::SendControl(ControlMsg::RequestKeyframe));
            }
        }
    }

    fn poll_async_output(
        &mut self,
        event_tx: &mpsc::Sender<ViewerEvent>,
        cmd_tx: &mpsc::Sender<ViewerCommand>,
        frames_decoded: &AtomicU64,
    ) {
        match self.decoder.poll_output() {
            Ok(Some(bgra)) => self.emit_frame(bgra, event_tx, frames_decoded),
            Ok(None) => {
                if !self.decoded_any {
                    let timed_out = self
                        .stalled_hw_since
                        .is_some_and(|t| t.elapsed() >= self.stall_fallback_timeout);
                    if self.codec_pref == CodecPreference::Auto && timed_out {
                        let replay = self.last_idr_nal.clone();
                        self.switch_to_software_decoder(
                            "stalled initial keyframe (0 frames after timeout)",
                            replay,
                            event_tx,
                            cmd_tx,
                            frames_decoded,
                        );
                    }
                } else if self
                    .hw_pending_since
                    .is_some_and(|t| t.elapsed() >= self.post_first_poll_cap)
                {
                    self.hw_pending_since = None;
                }
            }
            Err(e) => {
                if self.codec_pref == CodecPreference::Auto {
                    let reason = format!("async output poll error: {e}");
                    let replay = self.last_idr_nal.clone();
                    self.switch_to_software_decoder(
                        &reason,
                        replay,
                        event_tx,
                        cmd_tx,
                        frames_decoded,
                    );
                } else {
                    warn!(error = %e, "HW decoder async output poll error");
                    self.hw_pending_since = None;
                }
            }
        }
    }

    fn ensure_codec(
        &mut self,
        codec: VideoCodec,
        event_tx: &mpsc::Sender<ViewerEvent>,
        cmd_tx: &mpsc::Sender<ViewerCommand>,
    ) -> bool {
        if codec == self.active_codec {
            return true;
        }
        if codec == VideoCodec::H265 && self.h265_fallback_requested {
            // Drop stale in-flight H.265 frames while waiting for host's H.264 IDR.
            return false;
        }
        match create_decoder_for(codec, self.codec_pref) {
            Ok((dec, backend)) => {
                info!(
                    codec = codec.label(),
                    decoder = backend.label(),
                    "switched viewer decoder to match incoming video stream"
                );
                self.decoder = dec;
                self.active_codec = codec;
                self.backend = backend;
                self.decoded_any = false;
                self.last_idr_nal = None;
                self.consecutive_errors = 0;
                self.silent_packets_without_frame = 0;
                self.stalled_hw_since = None;
                self.hw_pending_since = None;
                let _ = event_tx.try_send(ViewerEvent::VideoCodecChanged(codec));
                let _ = event_tx.try_send(ViewerEvent::DecoderChanged(backend.label()));
                true
            }
            Err(e) => {
                warn!(
                    codec = codec.label(),
                    error = %e,
                    "failed to switch viewer decoder"
                );
                if codec == VideoCodec::H265 && !self.h265_fallback_requested {
                    self.fallback_from_h265_to_h264(
                        "H.265 decoder initialization failed",
                        event_tx,
                        cmd_tx,
                    );
                }
                false
            }
        }
    }

    fn handle_item(
        &mut self,
        item: DecodeWorkItem,
        event_tx: &mpsc::Sender<ViewerEvent>,
        cmd_tx: &mpsc::Sender<ViewerCommand>,
        frames_decoded: &AtomicU64,
    ) {
        match item {
            DecodeWorkItem::PrepareCodec(codec) => {
                let _ = self.ensure_codec(codec, event_tx, cmd_tx);
            }
            DecodeWorkItem::Packet(pkt) => {
                self.decode_packet(pkt, event_tx, cmd_tx, frames_decoded);
            }
        }
    }

    fn decode_packet(
        &mut self,
        pkt: EncodedVideoInput,
        event_tx: &mpsc::Sender<ViewerEvent>,
        cmd_tx: &mpsc::Sender<ViewerCommand>,
        frames_decoded: &AtomicU64,
    ) {
        if !self.ensure_codec(pkt.codec, event_tx, cmd_tx) {
            return;
        }

        let cache_idr = cfg!(target_os = "windows") || self.active_codec == VideoCodec::H264;
        if cache_idr
            && !self.decoded_any
            && (self.last_idr_nal.is_none()
                || pkt.keyframe
                || (self.active_codec == VideoCodec::H264 && is_idr_annex_b(&pkt.data)))
        {
            self.last_idr_nal = Some(pkt.data.clone());
        }

        let decode_res = self
            .decoder
            .decode_with_dims(&pkt.data, pkt.width, pkt.height);
        if let Some(actual) = self.decoder.active_backend()
            && actual != self.backend
        {
            let prev = self.backend;
            self.backend = actual;
            let _ = event_tx.try_send(ViewerEvent::DecoderChanged(actual.label()));
            if !prev.is_software() && actual.is_software() {
                let _ = event_tx.try_send(ViewerEvent::CodecFallback(format!(
                    "{} {} -> {} (decoder internal fallback)",
                    self.active_codec.label(),
                    prev.label(),
                    actual.label()
                )));
            }
        }

        match decode_res {
            Ok(Some(bgra)) => self.emit_frame(bgra, event_tx, frames_decoded),
            Ok(None) => {
                if !self.backend.is_software() {
                    self.hw_pending_since.get_or_insert_with(Instant::now);
                }
                if !self.decoded_any {
                    self.stalled_hw_since.get_or_insert_with(Instant::now);
                    self.silent_packets_without_frame =
                        self.silent_packets_without_frame.saturating_add(1);
                    let stalled_long_enough = self
                        .stalled_hw_since
                        .is_some_and(|t| t.elapsed() >= self.silent_grace);
                    if self.codec_pref == CodecPreference::Auto
                        && !self.backend.is_software()
                        && (self.silent_packets_without_frame >= 10
                            || (self.silent_packets_without_frame >= 5 && stalled_long_enough))
                    {
                        let replay = self.last_idr_nal.clone();
                        self.switch_to_software_decoder(
                            "consecutive packets produced no output frame",
                            replay,
                            event_tx,
                            cmd_tx,
                            frames_decoded,
                        );
                    }
                }
            }
            Err(e) => {
                self.consecutive_errors = self.consecutive_errors.saturating_add(1);
                let is_fallback_target = self.backend != CodecBackend::OpenH264
                    && !(self.backend == CodecBackend::FfmpegSoftware
                        && self.active_codec == VideoCodec::H264);
                let should_fallback = self.codec_pref == CodecPreference::Auto
                    && is_fallback_target
                    && ((!self.decoded_any && self.consecutive_errors >= 3)
                        || self.consecutive_errors >= 6);
                if should_fallback {
                    let reason = format!("decode error: {e}");
                    let replay = if cfg!(target_os = "windows")
                        || self.active_codec == VideoCodec::H264
                    {
                        if pkt.keyframe
                            || (self.active_codec == VideoCodec::H264 && is_idr_annex_b(&pkt.data))
                        {
                            Some(pkt.data)
                        } else {
                            self.last_idr_nal.clone().or(Some(pkt.data))
                        }
                    } else {
                        None
                    };
                    self.switch_to_software_decoder(
                        &reason,
                        replay,
                        event_tx,
                        cmd_tx,
                        frames_decoded,
                    );
                } else {
                    warn!(
                        codec = self.active_codec.label(),
                        error = %e,
                        "video decode error; requesting keyframe"
                    );
                    let _ =
                        cmd_tx.try_send(ViewerCommand::SendControl(ControlMsg::RequestKeyframe));
                }
            }
        }
    }

    fn run_loop(
        mut self,
        raw_nal_rx: std::sync::mpsc::Receiver<DecodeWorkItem>,
        event_tx: &mpsc::Sender<ViewerEvent>,
        cmd_tx: &mpsc::Sender<ViewerCommand>,
        frames_decoded: &AtomicU64,
    ) {
        loop {
            let item = if self.needs_async_poll() {
                match raw_nal_rx.recv_timeout(self.poll_interval) {
                    Ok(item) => item,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        self.poll_async_output(event_tx, cmd_tx, frames_decoded);
                        continue;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match raw_nal_rx.recv() {
                    Ok(item) => item,
                    Err(_) => break,
                }
            };
            self.handle_item(item, event_tx, cmd_tx, frames_decoded);
        }
    }
}

struct ViewerControlState<'a> {
    kind: TransportKind,
    decoder_label: &'static str,
    decode_tx: std::sync::mpsc::SyncSender<DecodeWorkItem>,
    event_tx: &'a mpsc::Sender<ViewerEvent>,
    cmd_tx: &'a mpsc::Sender<ViewerCommand>,
    latest_mouse: &'a Arc<Mutex<Option<(f32, f32)>>>,
    last_mouse_sent: Instant,
    quality_preset: &'a mut QualityPreset,
    abr: AbrController,
    rtt_ms: Arc<AtomicU64>,
    frames_received_total: Arc<AtomicU64>,
    stall_watchdog: VideoStallWatchdog,
    stream_paused: bool,
    clipboard: ClipboardWorker,
    file_engine: FileTransferEngine,
    next_transfer_id: u64,
    silent_mkdir_parents: HashMap<String, usize>,
    tunnel_mgr: ViewerTunnelManager,
}

async fn handle_viewer_command(
    cmd: ViewerCommand,
    st: &mut ViewerControlState<'_>,
    ctrl_tx: &mut FrameSender,
) -> bool {
    match cmd {
        ViewerCommand::SendControl(out_msg) => {
            match &out_msg {
                ControlMsg::SetStreamPaused { paused } => {
                    st.stream_paused = *paused;
                    if *paused {
                        st.stall_watchdog.reset();
                    }
                }
                ControlMsg::MouseWheel { .. }
                | ControlMsg::MouseButton { .. }
                | ControlMsg::KeyEvent { .. }
                | ControlMsg::TextInput { .. }
                    if !st.stream_paused =>
                {
                    st.stall_watchdog.on_active_input(
                        Instant::now(),
                        st.frames_received_total.load(Ordering::Relaxed),
                    );
                }
                _ => {}
            }
            // Before sending a click or wheel event, flush any pending mouse coordinate
            // so the click always lands at the exact latest cursor position.
            if matches!(
                out_msg,
                ControlMsg::MouseButton { .. } | ControlMsg::MouseWheel { .. }
            ) && let Some((x_norm, y_norm)) =
                st.latest_mouse.lock().ok().and_then(|mut g| g.take())
            {
                st.last_mouse_sent = Instant::now();
                if ctrl_tx
                    .send(&WireFrame::Control(ControlMsg::MouseMove {
                        x_norm,
                        y_norm,
                    }))
                    .await
                    .is_err()
                {
                    return false;
                }
            }
            ctrl_tx.send(&WireFrame::Control(out_msg)).await.is_ok()
        }
        ViewerCommand::SetQualityPreset(preset) => {
            *st.quality_preset = preset;
            let (bps, max_fps) = preset.target_params_for(st.kind);
            st.abr = AbrController::for_transport(st.kind, bps);
            ctrl_tx
                .send(&WireFrame::Control(ControlMsg::SetQuality {
                    bitrate_bps: bps,
                    max_fps,
                }))
                .await
                .is_ok()
        }
        ViewerCommand::UploadPath {
            local_path,
            remote_dest_dir,
            conflict,
        } => {
            let mut alloc = || {
                st.next_transfer_id += 1;
                st.next_transfer_id
            };
            let (msgs, evs) = st.file_engine.enqueue_outgoing_path(
                &mut alloc,
                &local_path,
                remote_dest_dir,
                FileTransferPurpose::DirectSave,
                conflict,
                true,
            );
            dispatch_transfer_events(st.event_tx, &st.clipboard, evs).await;
            for m in msgs {
                if let ControlMsg::FileMkdirRequest { path } = &m {
                    record_silent_mkdir(&mut st.silent_mkdir_parents, path);
                }
                if ctrl_tx.send(&WireFrame::Control(m)).await.is_err() {
                    return false;
                }
            }
            true
        }
        ViewerCommand::DownloadPath {
            remote_path,
            local_dest_dir,
            conflict,
        } => {
            st.next_transfer_id += 1;
            let id = st.next_transfer_id;
            let display_name = remote_path
                .rsplit(['/', '\\'])
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(&remote_path)
                .to_string();
            st.file_engine
                .register_download_dest_with_name(id, local_dest_dir, display_name);
            let req = ControlMsg::FileDownloadRequest {
                remote_path,
                transfer_id: id,
                conflict,
            };
            ctrl_tx.send(&WireFrame::Control(req)).await.is_ok()
        }
        ViewerCommand::CancelTransfer(id) => {
            let (msgs, evs) = st.file_engine.cancel_and_pump(id);
            dispatch_transfer_events(st.event_tx, &st.clipboard, evs).await;
            for m in msgs {
                if ctrl_tx.send(&WireFrame::Control(m)).await.is_err() {
                    return false;
                }
            }
            true
        }
        ViewerCommand::AddTunnel {
            local_port,
            target_host,
            target_port,
        } => {
            match st
                .tunnel_mgr
                .add_rule(local_port, target_host, target_port)
                .await
            {
                Ok(_) => {
                    let _ = st
                        .event_tx
                        .send(ViewerEvent::TunnelsUpdated(st.tunnel_mgr.snapshot()))
                        .await;
                }
                Err(e) => {
                    let _ = st
                        .event_tx
                        .try_send(ViewerEvent::Notice(format!("TCP 隧道创建失败：{e}")));
                }
            }
            true
        }
        ViewerCommand::RemoveTunnel(rule_id) => {
            st.tunnel_mgr.remove_rule(rule_id);
            let _ = st
                .event_tx
                .send(ViewerEvent::TunnelsUpdated(st.tunnel_mgr.snapshot()))
                .await;
            true
        }
    }
}

struct TransportExit {
    reason: String,
    fatal: bool,
}

impl TransportExit {
    fn recoverable(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            fatal: false,
        }
    }

    fn fatal(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            fatal: true,
        }
    }
}

enum HostControlStep {
    Continue,
    Disconnect(TransportExit),
}

async fn handle_host_control_msg(
    msg: ControlMsg,
    st: &mut ViewerControlState<'_>,
    ctrl_tx: &mut FrameSender,
) -> HostControlStep {
    match msg {
        ControlMsg::SessionHello {
            protocol_version,
            width,
            height,
            hostname,
            os,
            supported_codecs,
        } => {
            if protocol_version != PROTOCOL_VERSION {
                let reason = format!(
                    "protocol version mismatch (host v{protocol_version}, viewer v{PROTOCOL_VERSION}); please upgrade RelayDesk on both sides"
                );
                warn!(
                    host_version = protocol_version,
                    viewer_version = PROTOCOL_VERSION,
                    "disconnecting viewer due to protocol version mismatch"
                );
                return HostControlStep::Disconnect(TransportExit::fatal(reason));
            }
            let video_codec = supported_codecs
                .first()
                .copied()
                .unwrap_or(VideoCodec::H264);
            let _ = st
                .event_tx
                .send(ViewerEvent::Connected {
                    transport: st.kind,
                    hostname,
                    os,
                    width,
                    height,
                    decoder_backend: st.decoder_label,
                    video_codec,
                })
                .await;
            let _ = st
                .decode_tx
                .try_send(DecodeWorkItem::PrepareCodec(video_codec));
        }
        ControlMsg::DisplayList {
            displays,
            active_index,
            modes,
            is_headless,
        } => {
            let _ = st
                .event_tx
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
            let _ = st
                .event_tx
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
            let _ = st
                .event_tx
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
            let _ = st.event_tx.try_send(ViewerEvent::CursorPos {
                x_norm,
                y_norm,
                visible,
            });
        }
        ControlMsg::ClipboardText { text } => {
            if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
                warn!(
                    bytes = text.len(),
                    max = MAX_CLIPBOARD_TEXT_BYTES,
                    "dropping inbound clipboard text exceeding size limit"
                );
            } else if !st.clipboard.apply_text(text.clone()) {
                let _ = st.event_tx.try_send(ViewerEvent::Clipboard(text));
            }
        }
        ControlMsg::ClipboardImage { png } => {
            if st.clipboard.apply_image_png(png) {
                let _ = st.event_tx.try_send(ViewerEvent::Notice(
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
            if consume_silent_mkdir(&mut st.silent_mkdir_parents, &path) && error.is_none() {
                return HostControlStep::Continue;
            }
            let _ = st
                .event_tx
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
            let (replies, evs) = st.file_engine.handle_message(msg);
            dispatch_transfer_events(st.event_tx, &st.clipboard, evs).await;
            for r in replies {
                if ctrl_tx.send(&WireFrame::Control(r)).await.is_err() {
                    return HostControlStep::Disconnect(TransportExit::recoverable(
                        "control send failed",
                    ));
                }
            }
        }
        ControlMsg::TerminalOutput { id, data } => {
            let _ = st
                .event_tx
                .send(ViewerEvent::TerminalOutput { id, data })
                .await;
        }
        ControlMsg::TerminalClosed {
            id,
            exit_code,
            error,
        } => {
            let _ = st
                .event_tx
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
            if let Some(err) = st.tunnel_mgr.handle_remote_msg(msg) {
                let _ = st
                    .event_tx
                    .try_send(ViewerEvent::Notice(format!("TCP 隧道错误：{err}")));
            }
        }
        ControlMsg::Pong(sent_ms) => {
            let rtt = now_ms().saturating_sub(sent_ms);
            st.rtt_ms.store(rtt, Ordering::Relaxed);
        }
        ControlMsg::HostNotice { message } => {
            let _ = st.event_tx.try_send(ViewerEvent::Notice(message));
        }
        _ => {}
    }
    HostControlStep::Continue
}

async fn handle_viewer_clipboard_change(
    change: ClipboardChange,
    st: &mut ViewerControlState<'_>,
    ctrl_tx: &mut FrameSender,
) -> bool {
    match change {
        ClipboardChange::Text(text) => {
            let _ = st
                .cmd_tx
                .try_send(ViewerCommand::SendControl(ControlMsg::ClipboardText {
                    text,
                }));
        }
        ClipboardChange::ImagePng(png) => {
            if st
                .cmd_tx
                .try_send(ViewerCommand::SendControl(ControlMsg::ClipboardImage {
                    png,
                }))
                .is_ok()
            {
                let _ = st
                    .event_tx
                    .try_send(ViewerEvent::Notice("Clipboard image synced to remote".into()));
            }
        }
        ClipboardChange::Files { paths, truncated } => {
            let batch_id = next_clipboard_batch_id();
            let batch_total = paths.len() as u32;
            let purpose = FileTransferPurpose::ClipboardStage {
                batch_id,
                batch_total,
            };
            for path in paths {
                let mut alloc = || {
                    st.next_transfer_id += 1;
                    st.next_transfer_id
                };
                let (msgs, evs) = st.file_engine.enqueue_outgoing_path(
                    &mut alloc,
                    &path,
                    String::new(),
                    purpose,
                    FileConflictPolicy::Rename,
                    true,
                );
                dispatch_transfer_events(st.event_tx, &st.clipboard, evs).await;
                for m in msgs {
                    if ctrl_tx.send(&WireFrame::Control(m)).await.is_err() {
                        return false;
                    }
                }
            }
            let notice = if truncated > 0 {
                format!(
                    "Syncing {batch_total} clipboard file(s) to remote ({truncated} skipped, max 20)..."
                )
            } else {
                format!("Syncing {batch_total} clipboard file(s) to remote...")
            };
            let _ = st.event_tx.try_send(ViewerEvent::Notice(notice));
        }
    }
    true
}

struct DecodeLoopParams {
    raw_nal_rx: std::sync::mpsc::Receiver<DecodeWorkItem>,
    event_tx: mpsc::Sender<ViewerEvent>,
    cmd_tx: mpsc::Sender<ViewerCommand>,
    frames_decoded: Arc<AtomicU64>,
}

/// Dedicated OS decode thread pre-spawned alongside network connection handshakes so platform
/// decoder creation (`MediaCodec`, `FFmpeg`, `VA-API`) completes off the critical path
/// while keeping the decoder strictly affine to one OS thread.
struct PrewarmedDecoder {
    init_rx: Option<tokio::sync::oneshot::Receiver<Result<&'static str, String>>>,
    start_tx: Option<std::sync::mpsc::SyncSender<DecodeLoopParams>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl PrewarmedDecoder {
    fn spawn(initial_codec: VideoCodec, codec_pref: CodecPreference) -> Self {
        let (init_tx, init_rx) = tokio::sync::oneshot::channel::<Result<&'static str, String>>();
        let (start_tx, start_rx) = std::sync::mpsc::sync_channel::<DecodeLoopParams>(1);
        let thread = std::thread::spawn(move || {
            let init = match create_decoder_for(initial_codec, codec_pref) {
                Ok((dec, backend)) => Ok((dec, initial_codec, backend)),
                Err(crate::codec::CodecError::HardwareUnavailable(_))
                    if initial_codec == VideoCodec::H265 =>
                {
                    create_decoder_for(VideoCodec::H264, codec_pref)
                        .map(|(dec, backend)| (dec, VideoCodec::H264, backend))
                }
                Err(e) => Err(e),
            };
            match init {
                Ok((dec, active_codec, backend)) => {
                    info!(
                        codec = active_codec.label(),
                        decoder = backend.label(),
                        "viewer video decoder initialized"
                    );
                    let _ = init_tx.send(Ok(backend.label()));
                    let Ok(params) = start_rx.recv() else {
                        return;
                    };
                    VideoDecodeWorker::new(dec, active_codec, backend, codec_pref).run_loop(
                        params.raw_nal_rx,
                        &params.event_tx,
                        &params.cmd_tx,
                        &params.frames_decoded,
                    );
                }
                Err(e) => {
                    warn!(error = %e, "failed to initialize requested decoder");
                    let _ = init_tx.send(Err(e.to_string()));
                }
            }
        });
        Self {
            init_rx: Some(init_rx),
            start_tx: Some(start_tx),
            thread: Some(thread),
        }
    }

    fn attach(
        mut self,
        params: DecodeLoopParams,
    ) -> (
        tokio::sync::oneshot::Receiver<Result<&'static str, String>>,
        std::thread::JoinHandle<()>,
    ) {
        if let Some(tx) = self.start_tx.take() {
            let _ = tx.send(params);
        }
        let init_rx = self
            .init_rx
            .take()
            .expect("PrewarmedDecoder attached only once");
        let thread = self
            .thread
            .take()
            .expect("PrewarmedDecoder attached only once");
        (init_rx, thread)
    }
}

impl Drop for PrewarmedDecoder {
    fn drop(&mut self) {
        // Dropping `start_tx` wakes an unattached decode thread so it releases its decoder and exits.
        drop(self.start_tx.take());
    }
}

/// Rate-limit overflow-triggered `RequestKeyframe` messages so a burst of dropped frames never
/// causes an infinite "large IDR -> queue burst -> drop -> another large IDR" feedback storm.
fn should_request_overflow_idr(last_sent: &mut Option<Instant>, now: Instant) -> bool {
    if last_sent.is_some_and(|t| now.saturating_duration_since(t) < VIEWER_OVERFLOW_IDR_COOLDOWN) {
        return false;
    }
    *last_sent = Some(now);
    true
}

async fn run_viewer_transport(
    transport: DualSessionTransport,
    codec_pref: CodecPreference,
    viewer_codecs: Vec<VideoCodec>,
    prewarmed_decoder: Option<PrewarmedDecoder>,
    channels: &ViewerDriverChannels,
    cmd_rx: &mut mpsc::Receiver<ViewerCommand>,
    quality_preset: &mut QualityPreset,
) -> TransportExit {
    let event_tx = &channels.event_tx;
    let cmd_tx = &channels.cmd_tx;
    let latest_mouse = &channels.latest_mouse;
    let mouse_wake = &channels.mouse_wake;
    let pending_releases = &channels.pending_releases;
    let release_wake = &channels.release_wake;
    let closed = &channels.closed;
    let kind = transport.kind;
    let mut video_rx = transport.video.rx;
    let mut ctrl_tx = transport.ctrl.tx;
    let mut ctrl_rx = transport.ctrl.rx;

    // Announce our protocol version and supported video codecs immediately (also wakes host relay).
    let preferred_codec = viewer_codecs
        .first()
        .copied()
        .unwrap_or(VideoCodec::H264);
    if let Err(e) = ctrl_tx
        .send(&WireFrame::Control(ControlMsg::SessionHello {
            protocol_version: PROTOCOL_VERSION,
            width: 0,
            height: 0,
            hostname: String::new(),
            os: std::env::consts::OS.to_string(),
            supported_codecs: viewer_codecs,
        }))
        .await
    {
        return TransportExit::recoverable(format!("handshake failed: {e}"));
    }

    // Request an initial IDR keyframe right away.
    if let Err(e) = ctrl_tx
        .send(&WireFrame::Control(ControlMsg::RequestKeyframe))
        .await
    {
        return TransportExit::recoverable(format!("handshake failed: {e}"));
    }

    // Apply initial/persisted quality preset right away.
    let (init_bps, init_fps) = quality_preset.target_params_for(kind);
    let _ = ctrl_tx
        .send(&WireFrame::Control(ControlMsg::SetQuality {
            bitrate_bps: init_bps,
            max_fps: init_fps,
        }))
        .await;

    let rtt_ms = Arc::new(AtomicU64::new(0));
    let bytes_in = Arc::new(AtomicU64::new(0));
    let frames_received_total = Arc::new(AtomicU64::new(0));
    let frames_decoded = Arc::new(AtomicU64::new(0));
    let frames_dropped = Arc::new(AtomicU64::new(0));

    // Dedicated blocking video decode thread (reuses the pre-warmed decoder started alongside
    // network handshakes when available) and non-blocking video receive task started immediately.
    let (raw_nal_tx, raw_nal_rx) =
        std::sync::mpsc::sync_channel::<DecodeWorkItem>(VIDEO_DECODE_QUEUE_CAP);
    let decode_ctrl_tx = raw_nal_tx.clone();
    let prewarmed =
        prewarmed_decoder.unwrap_or_else(|| PrewarmedDecoder::spawn(preferred_codec, codec_pref));
    let (init_rx, decode_thread) = prewarmed.attach(DecodeLoopParams {
        raw_nal_rx,
        event_tx: event_tx.clone(),
        cmd_tx: cmd_tx.clone(),
        frames_decoded: Arc::clone(&frames_decoded),
    });

    // Start receiving video frames immediately without waiting for decoder label resolution.
    let bytes_in_v = Arc::clone(&bytes_in);
    let rx_total_v = Arc::clone(&frames_received_total);
    let drops_v = Arc::clone(&frames_dropped);
    let cmd_for_idr = cmd_tx.clone();
    let video_task = tokio::spawn(async move {
        let mut last_overflow_idr: Option<Instant> = None;
        while let Ok(Some(frame)) = video_rx.recv().await {
            if let WireFrame::Video(vf) = frame {
                bytes_in_v.fetch_add(vf.data.len() as u64, Ordering::Relaxed);
                rx_total_v.fetch_add(1, Ordering::Relaxed);
                let input = EncodedVideoInput {
                    codec: vf.codec,
                    width: vf.width,
                    height: vf.height,
                    keyframe: vf.keyframe,
                    data: vf.data,
                };
                if raw_nal_tx.try_send(DecodeWorkItem::Packet(input)).is_err() {
                    drops_v.fetch_add(1, Ordering::Relaxed);
                    if should_request_overflow_idr(&mut last_overflow_idr, Instant::now()) {
                        let _ = cmd_for_idr.try_send(ViewerCommand::SendControl(
                            ControlMsg::RequestKeyframe,
                        ));
                    }
                }
            }
        }
    });

    let decoder_label = match init_rx.await {
        Ok(Ok(label)) => label,
        Ok(Err(err)) => {
            drop(decode_ctrl_tx);
            ctrl_tx.close().await;
            video_task.abort();
            let _ = video_task.await;
            let _ = tokio::task::spawn_blocking(move || {
                let _ = decode_thread.join();
            })
            .await;
            return TransportExit::fatal(format!("视频解码器初始化失败：{err}"));
        }
        Err(_) => {
            drop(decode_ctrl_tx);
            ctrl_tx.close().await;
            video_task.abort();
            let _ = video_task.await;
            let _ = tokio::task::spawn_blocking(move || {
                let _ = decode_thread.join();
            })
            .await;
            return TransportExit::fatal("视频解码器初始化失败：解码线程意外退出");
        }
    };

    // Control + Ping + Stats + ABR + Stall Watchdog + Coalesced Mouse + Background Clipboard + File Transfer loop
    let mut ping_tick = tokio::time::interval(Duration::from_secs(2));
    let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
    let mut abr_tick = tokio::time::interval(Duration::from_secs(2));
    let mut watchdog_tick = tokio::time::interval(Duration::from_millis(400));
    let mut last_stats_at = Instant::now();
    let mut last_abr_rx_frames = frames_received_total.load(Ordering::Relaxed);
    let (clipboard, mut clip_rx) = ClipboardWorker::spawn();
    let mut clip_open = true;
    let (tunnel_ctrl_tx, mut tunnel_ctrl_rx) = mpsc::channel::<ControlMsg>(128);
    let (tunnel_mgr, mut tunnel_accept_rx) = ViewerTunnelManager::new(tunnel_ctrl_tx);
    let mut tunnel_ctrl_open = true;

    let mut st = ViewerControlState {
        kind,
        decoder_label,
        decode_tx: decode_ctrl_tx,
        event_tx,
        cmd_tx,
        latest_mouse,
        last_mouse_sent: Instant::now() - MOUSE_MOVE_MIN_INTERVAL,
        quality_preset,
        abr: AbrController::for_transport(kind, init_bps),
        rtt_ms: Arc::clone(&rtt_ms),
        frames_received_total: Arc::clone(&frames_received_total),
        stall_watchdog: VideoStallWatchdog::new(),
        stream_paused: false,
        clipboard,
        file_engine: FileTransferEngine::new_viewer(),
        next_transfer_id: 1,
        silent_mkdir_parents: HashMap::new(),
        tunnel_mgr,
    };

    let exit = loop {
        if closed.load(Ordering::Acquire) {
            break TransportExit::recoverable("disconnected by user");
        }
        tokio::select! {
            biased;
            Some(cmd) = cmd_rx.recv() => {
                if !handle_viewer_command(cmd, &mut st, &mut ctrl_tx).await {
                    break TransportExit::recoverable("control send failed");
                }
            }
            _ = release_wake.notified() => {}
            _ = mouse_wake.notified() => {
                let elapsed = st.last_mouse_sent.elapsed();
                if elapsed < MOUSE_MOVE_MIN_INTERVAL {
                    tokio::time::sleep(MOUSE_MOVE_MIN_INTERVAL - elapsed).await;
                }
                let pending = st.latest_mouse.lock().ok().and_then(|mut g| g.take());
                if let Some((x_norm, y_norm)) = pending {
                    st.last_mouse_sent = Instant::now();
                    if ctrl_tx
                        .send(&WireFrame::Control(ControlMsg::MouseMove { x_norm, y_norm }))
                        .await
                        .is_err()
                    {
                        break TransportExit::recoverable("control send failed");
                    }
                }
            }
            incoming = ctrl_rx.recv() => {
                match incoming {
                    Ok(Some(WireFrame::Control(msg))) => {
                        if let HostControlStep::Disconnect(exit) =
                            handle_host_control_msg(msg, &mut st, &mut ctrl_tx).await
                        {
                            break exit;
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break TransportExit::recoverable("remote closed connection"),
                    Err(e) => break TransportExit::recoverable(format!("connection error: {e}")),
                }
            }
            _ = ping_tick.tick() => {
                if ctrl_tx.send(&WireFrame::Control(ControlMsg::Ping(now_ms()))).await.is_err() {
                    break TransportExit::recoverable("control channel closed");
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
                let tunnels = st.tunnel_mgr.snapshot();
                if !tunnels.is_empty() {
                    let _ = event_tx.try_send(ViewerEvent::TunnelsUpdated(tunnels));
                }
            }
            _ = abr_tick.tick() => {
                let dropped = frames_dropped.swap(0, Ordering::Relaxed);
                let cur_rx = st.frames_received_total.load(Ordering::Relaxed);
                let video_active = cur_rx != last_abr_rx_frames;
                last_abr_rx_frames = cur_rx;
                if *st.quality_preset == QualityPreset::AutoAbr
                    && let Some(next_bps) = st.abr.on_sample_with_activity(
                        rtt_ms.load(Ordering::Relaxed),
                        dropped,
                        video_active,
                    )
                {
                    let _ = ctrl_tx
                        .send(&WireFrame::Control(ControlMsg::SetQuality {
                            bitrate_bps: next_bps,
                            max_fps: 30,
                        }))
                        .await;
                }
            }
            _ = watchdog_tick.tick() => {
                if !st.stream_paused
                    && st.stall_watchdog.poll_recovery(
                        Instant::now(),
                        st.frames_received_total.load(Ordering::Relaxed),
                    )
                {
                    tracing::debug!("post-input video stall detected; requesting recovery keyframe");
                    if ctrl_tx
                        .send(&WireFrame::Control(ControlMsg::RequestKeyframe))
                        .await
                        .is_err()
                    {
                        break TransportExit::recoverable("control send failed");
                    }
                }
            }
            Some(conn) = tunnel_accept_rx.recv() => {
                st.tunnel_mgr.on_accepted(conn);
                let _ = event_tx.try_send(ViewerEvent::TunnelsUpdated(st.tunnel_mgr.snapshot()));
            }
            maybe_tmsg = tunnel_ctrl_rx.recv(), if tunnel_ctrl_open => {
                let Some(tmsg) = maybe_tmsg else {
                    tunnel_ctrl_open = false;
                    continue;
                };
                if ctrl_tx.send(&WireFrame::Control(tmsg)).await.is_err() {
                    break TransportExit::recoverable("control send failed");
                }
            }
            maybe_change = clip_rx.recv(), if clip_open => {
                let Some(change) = maybe_change else {
                    clip_open = false;
                    continue;
                };
                if !handle_viewer_clipboard_change(change, &mut st, &mut ctrl_tx).await {
                    break TransportExit::recoverable("control send failed");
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
                break TransportExit::recoverable("control send failed");
            }
        }
    };

    if let Ok(mut q) = pending_releases.lock() {
        q.clear();
    }
    drop(st);
    ctrl_tx.close().await;
    video_task.abort();
    let _ = video_task.await;
    let _ = tokio::task::spawn_blocking(move || {
        let _ = decode_thread.join();
    })
    .await;
    exit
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

    #[tokio::test]
    async fn happy_eyeballs_prefers_fast_lan_and_starts_relay_after_head_start() {
        let relay_started = Arc::new(AtomicBool::new(false));
        let rs = Arc::clone(&relay_started);
        let winner = race_lan_and_relay(
            async { Ok::<_, anyhow::Error>("lan") },
            move || {
                rs.store(true, Ordering::SeqCst);
                async { Ok::<_, anyhow::Error>("relay") }
            },
            Duration::from_millis(60),
        )
        .await
        .unwrap();
        assert_eq!(winner, "lan");
        assert!(!relay_started.load(Ordering::SeqCst), "fast LAN must never dial relay");

        // Fast LAN rejection must dial relay immediately without waiting the head-start window.
        let started = Instant::now();
        let winner = race_lan_and_relay(
            async { Err::<&str, _>(anyhow::anyhow!("connection refused")) },
            || async { Ok::<_, anyhow::Error>("relay") },
            Duration::from_millis(500),
        )
        .await
        .unwrap();
        assert_eq!(winner, "relay");
        assert!(started.elapsed() < Duration::from_millis(150));

        // Zero head-start (mismatched local subnet) starts relay immediately in parallel with LAN.
        let started_zero = Instant::now();
        let winner_zero = race_lan_and_relay(
            async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                Ok::<_, anyhow::Error>("lan")
            },
            || async { Ok::<_, anyhow::Error>("relay") },
            Duration::ZERO,
        )
        .await
        .unwrap();
        assert_eq!(winner_zero, "relay");
        assert!(started_zero.elapsed() < Duration::from_millis(50));

        // Silently hanging LAN probe starts relay right after head start instead of waiting full timeout.
        let started = Instant::now();
        let winner = race_lan_and_relay(
            async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Err::<&str, _>(anyhow::anyhow!("timeout"))
            },
            || async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Ok::<_, anyhow::Error>("relay")
            },
            Duration::from_millis(30),
        )
        .await
        .unwrap();
        assert_eq!(winner, "relay");
        assert!(started.elapsed() < Duration::from_millis(250));
    }

    #[test]
    fn abr_controller_steps_down_on_congestion_and_recovers_cleanly() {
        let mut abr = AbrController::new(4_000_000);
        // Pre-pong 0ms tick must be ignored without changing bitrate or poisoning base RTT.
        assert!(abr.on_sample(0, 0).is_none());

        let lowered = abr.on_sample(180, 1).expect("should drop on high RTT + drop");
        assert!(lowered < 4_000_000);
        assert!(lowered >= AbrController::MIN_BPS);

        // 2 consecutive clean low-inflation intervals ramp bitrate back up.
        assert!(abr.on_sample(20, 0).is_none());
        let raised = abr.on_sample(20, 0).expect("should ramp up after 2 clean intervals");
        assert!(raised > lowered);

        // Low Ctrl RTT with zero incoming video frames must never ramp bitrate upward.
        let before_idle = abr.current_bps();
        for _ in 0..5 {
            assert!(abr.on_sample_with_activity(18, 0, false).is_none());
        }
        assert_eq!(abr.current_bps(), before_idle);
        // Active frames resume clean ramp-up.
        assert!(abr.on_sample_with_activity(18, 0, true).is_none());
        assert!(abr.on_sample_with_activity(18, 0, true).is_some());
    }

    #[test]
    fn video_stall_watchdog_recovers_after_scroll_blackhole_without_false_triggers() {
        let mut wd = VideoStallWatchdog::new();
        let t0 = Instant::now();

        // Continuous scrolling while rx_frames stays frozen at 10 must fire at 1.2s (not reset).
        wd.on_active_input(t0, 10);
        wd.on_active_input(t0 + Duration::from_millis(500), 10);
        assert!(!wd.poll_recovery(t0 + Duration::from_millis(1100), 10));
        assert!(wd.poll_recovery(t0 + Duration::from_millis(1250), 10));

        // Cooldown prevents spamming another IDR within 3s even if user keeps scrolling.
        wd.on_active_input(t0 + Duration::from_millis(1300), 10);
        assert!(!wd.poll_recovery(t0 + Duration::from_millis(2600), 10));
        assert!(wd.poll_recovery(t0 + Duration::from_millis(4300), 10));

        // Any incoming frame after input cancels pending recovery cleanly.
        let t_ok = t0 + Duration::from_secs(10);
        wd.on_active_input(t_ok, 11);
        assert!(!wd.poll_recovery(t_ok + Duration::from_secs(2), 12));
    }

    #[test]
    fn abr_controller_recovers_on_high_baseline_mobile_relay_rtt() {
        let mut abr = AbrController::new(3_500_000);
        // Establish steady 75ms mobile 4G/5G relay baseline (never drops bitrate).
        assert!(abr.on_sample(75, 0).is_none());
        // Transient congestion spike + drop reduces bitrate.
        let lowered = abr.on_sample(210, 1).expect("should step down on spike");
        assert!(lowered < 3_500_000);
        assert!(lowered >= AbrController::MIN_BPS);

        // Returning to normal 75–85ms mobile RTT (inflation < 30ms) must recover cleanly
        // instead of getting stuck below a hardcoded 60ms ceiling.
        assert!(abr.on_sample(78, 0).is_none());
        let recovered = abr
            .on_sample(82, 0)
            .expect("mobile relay link must recover at steady baseline RTT");
        assert!(recovered > lowered);

        // Sustained absolute severe latency (>=260ms) still steps down even without drops.
        let severe = abr.on_sample(280, 0).expect("severe RTT must step down");
        assert!(severe < recovered);
    }

    #[test]
    fn abr_controller_caps_relay_auto_bitrate_while_preserving_lan_and_manual_presets() {
        assert_eq!(
            QualityPreset::AutoAbr.target_params_for(TransportKind::RelayWss),
            (AbrController::RELAY_INIT_BPS, 30)
        );
        assert_eq!(
            QualityPreset::AutoAbr.target_params_for(TransportKind::LanDirect),
            (3_500_000, 30)
        );
        assert_eq!(
            QualityPreset::High.target_params_for(TransportKind::RelayWss),
            (8_000_000, 60)
        );

        let mut relay_abr = AbrController::for_transport(
            TransportKind::RelayWss,
            AbrController::RELAY_INIT_BPS,
        );
        for _ in 0..20 {
            let _ = relay_abr.on_sample(20, 0);
        }
        assert_eq!(relay_abr.current_bps(), AbrController::RELAY_MAX_BPS);

        let mut lan_abr = AbrController::for_transport(TransportKind::LanDirect, 3_500_000);
        for _ in 0..20 {
            let _ = lan_abr.on_sample(2, 0);
        }
        assert_eq!(lan_abr.current_bps(), AbrController::MAX_BPS);
    }

    #[test]
    fn overflow_idr_helper_enforces_cooldown_to_prevent_keyframe_storms() {
        let mut last = None;
        let t0 = Instant::now();
        assert!(should_request_overflow_idr(&mut last, t0));
        assert!(!should_request_overflow_idr(
            &mut last,
            t0 + Duration::from_millis(200)
        ));
        assert!(!should_request_overflow_idr(
            &mut last,
            t0 + Duration::from_millis(1900)
        ));
        assert!(should_request_overflow_idr(
            &mut last,
            t0 + VIEWER_OVERFLOW_IDR_COOLDOWN
        ));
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

    struct MockAsyncHwDecoder {
        decode_responses: VecDeque<Result<Option<BgraFrame>, crate::codec::CodecError>>,
        poll_responses: VecDeque<Result<Option<BgraFrame>, crate::codec::CodecError>>,
    }

    impl VideoDecoder for MockAsyncHwDecoder {
        fn decode(&mut self, _nal_annex_b: &[u8]) -> Result<Option<BgraFrame>, crate::codec::CodecError> {
            self.decode_responses.pop_front().unwrap_or(Ok(None))
        }

        fn poll_output(&mut self) -> Result<Option<BgraFrame>, crate::codec::CodecError> {
            self.poll_responses.pop_front().unwrap_or(Ok(None))
        }
    }

    fn dummy_frame(w: u32, h: u32) -> BgraFrame {
        BgraFrame::from_tight(w, h, vec![128u8; (w as usize) * (h as usize) * 4]).unwrap()
    }

    fn encode_real_idr(w: u32, h: u32) -> bytes::Bytes {
        use crate::codec::{EncoderConfig, OpenH264Encoder, VideoEncoder};
        let mut enc = OpenH264Encoder::new(EncoderConfig {
            preference: CodecPreference::SoftwareOnly,
            skip_identical_frames: false,
            ..Default::default()
        });
        let frame = dummy_frame(w, h);
        enc.encode(&frame, true)
            .unwrap()
            .expect("OpenH264 must emit IDR")
            .data
    }

    fn h264_input(data: bytes::Bytes, keyframe: bool) -> EncodedVideoInput {
        EncodedVideoInput {
            codec: VideoCodec::H264,
            width: 320,
            height: 180,
            keyframe,
            data,
        }
    }

    #[test]
    fn video_decode_worker_polls_steady_state_async_output_after_first_frame() {
        let mock = MockAsyncHwDecoder {
            decode_responses: VecDeque::from([Ok(None), Ok(None)]),
            poll_responses: VecDeque::from([
                Ok(Some(dummy_frame(640, 360))),
                Ok(Some(dummy_frame(1280, 720))),
            ]),
        };
        let mut worker = VideoDecodeWorker::new(
            Box::new(mock),
            VideoCodec::H264,
            CodecBackend::MediaCodec,
            CodecPreference::Auto,
        );
        let (ev_tx, mut ev_rx) = mpsc::channel(8);
        let (cmd_tx, _cmd_rx) = mpsc::channel(8);
        let frames = AtomicU64::new(0);

        // 1. Initial IDR buffered asynchronously (`Ok(None)`) -> `poll_async_output` delivers Frame 1.
        worker.decode_packet(
            h264_input(bytes::Bytes::from_static(&[0, 0, 0, 1, 0x65, 1]), true),
            &ev_tx,
            &cmd_tx,
            &frames,
        );
        assert!(worker.needs_async_poll());
        worker.poll_async_output(&ev_tx, &cmd_tx, &frames);
        assert!(matches!(ev_rx.try_recv(), Ok(ViewerEvent::Frame(f)) if (f.width, f.height) == (640, 360)));
        assert!(!worker.needs_async_poll());

        // 2. Post-first-frame resize packet buffered asynchronously (`Ok(None)`) -> must STILL poll
        //    and deliver Frame 2 without falling back to OpenH264.
        worker.decode_packet(
            h264_input(bytes::Bytes::from_static(&[0, 0, 0, 1, 0x65, 2]), true),
            &ev_tx,
            &cmd_tx,
            &frames,
        );
        assert!(worker.needs_async_poll());
        worker.poll_async_output(&ev_tx, &cmd_tx, &frames);
        assert!(matches!(ev_rx.try_recv(), Ok(ViewerEvent::Frame(f)) if (f.width, f.height) == (1280, 720)));
        assert_eq!(worker.backend, CodecBackend::MediaCodec);
        assert_eq!(frames.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn video_decode_worker_falls_back_to_openh264_with_idr_replay_on_error_and_stall() {
        let real_idr = encode_real_idr(320, 180);
        let non_idr = bytes::Bytes::from_static(&[0, 0, 0, 1, 0x41, 0x9A]);

        // Case A: 3 consecutive HW decode errors trigger OpenH264 fallback and replay stored IDR
        // even when the failing packet was a P-frame.
        let failing_hw = MockAsyncHwDecoder {
            decode_responses: VecDeque::from([
                Err(crate::codec::CodecError::H264("err1".into())),
                Err(crate::codec::CodecError::H264("err2".into())),
                Err(crate::codec::CodecError::H264("err3".into())),
            ]),
            poll_responses: VecDeque::new(),
        };
        let mut worker = VideoDecodeWorker::new(
            Box::new(failing_hw),
            VideoCodec::H264,
            CodecBackend::MediaCodec,
            CodecPreference::Auto,
        );
        let (ev_tx, mut ev_rx) = mpsc::channel(8);
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let frames = AtomicU64::new(0);

        worker.decode_packet(h264_input(real_idr.clone(), true), &ev_tx, &cmd_tx, &frames);
        worker.decode_packet(h264_input(non_idr.clone(), false), &ev_tx, &cmd_tx, &frames);
        worker.decode_packet(h264_input(non_idr, false), &ev_tx, &cmd_tx, &frames);
        assert!(worker.backend.is_software());
        assert!(matches!(
            ev_rx.try_recv(),
            Ok(ViewerEvent::DecoderChanged(label)) if label.starts_with("SW: ")
        ));
        assert!(matches!(ev_rx.try_recv(), Ok(ViewerEvent::Frame(f)) if (f.width, f.height) == (320, 180)));
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(ViewerCommand::SendControl(ControlMsg::RequestKeyframe))
        ));

        // Case B: Initial stall timeout falls back to software decoder and replays stored IDR.
        let stalled_hw = MockAsyncHwDecoder {
            decode_responses: VecDeque::from([Ok(None)]),
            poll_responses: VecDeque::from([Ok(None)]),
        };
        let mut stalled_worker = VideoDecodeWorker::new(
            Box::new(stalled_hw),
            VideoCodec::H264,
            CodecBackend::MediaCodec,
            CodecPreference::Auto,
        );
        stalled_worker.stall_fallback_timeout = Duration::ZERO;
        let (ev_tx2, mut ev_rx2) = mpsc::channel(8);
        let (cmd_tx2, _cmd_rx2) = mpsc::channel(8);
        let frames2 = AtomicU64::new(0);

        stalled_worker.decode_packet(h264_input(real_idr.clone(), true), &ev_tx2, &cmd_tx2, &frames2);
        stalled_worker.poll_async_output(&ev_tx2, &cmd_tx2, &frames2);
        assert!(stalled_worker.backend.is_software());
        assert!(matches!(
            ev_rx2.try_recv(),
            Ok(ViewerEvent::DecoderChanged(label)) if label.starts_with("SW: ")
        ));
        assert!(matches!(ev_rx2.try_recv(), Ok(ViewerEvent::Frame(f)) if (f.width, f.height) == (320, 180)));
    }

    #[test]
    fn video_decode_worker_falls_back_from_h265_to_h264_by_requesting_host_codec_switch() {
        let failing_hevc = MockAsyncHwDecoder {
            decode_responses: VecDeque::from([
                Err(crate::codec::CodecError::H264("hevc err1".into())),
                Err(crate::codec::CodecError::H264("hevc err2".into())),
                Err(crate::codec::CodecError::H264("hevc err3".into())),
            ]),
            poll_responses: VecDeque::new(),
        };
        let initial_backend = if cfg!(target_os = "windows") {
            CodecBackend::FfmpegSoftware
        } else {
            CodecBackend::MediaCodec
        };
        let mut worker = VideoDecodeWorker::new(
            Box::new(failing_hevc),
            VideoCodec::H265,
            initial_backend,
            CodecPreference::Auto,
        );
        let (ev_tx, mut ev_rx) = mpsc::channel(8);
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let frames = AtomicU64::new(0);
        let hevc_pkt = || EncodedVideoInput {
            codec: VideoCodec::H265,
            width: 1920,
            height: 1080,
            keyframe: true,
            data: bytes::Bytes::from_static(&[0, 0, 0, 1, 0x26, 0x01]),
        };

        worker.decode_packet(hevc_pkt(), &ev_tx, &cmd_tx, &frames);
        worker.decode_packet(hevc_pkt(), &ev_tx, &cmd_tx, &frames);
        worker.decode_packet(hevc_pkt(), &ev_tx, &cmd_tx, &frames);

        assert_eq!(worker.active_codec, VideoCodec::H264);
        assert!(worker.h265_fallback_requested);
        assert!(matches!(
            ev_rx.try_recv(),
            Ok(ViewerEvent::VideoCodecChanged(VideoCodec::H264))
        ));
        assert!(matches!(ev_rx.try_recv(), Ok(ViewerEvent::DecoderChanged(_))));
        let mut saw_switch = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            if matches!(
                cmd,
                ViewerCommand::SendControl(ControlMsg::SwitchVideoCodec {
                    codec: VideoCodec::H264
                })
            ) {
                saw_switch = true;
            }
        }
        assert!(saw_switch, "H.265 fallback must instruct host to switch to H.264");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn video_decode_worker_h265_hw_falls_back_to_ffmpeg_sw_before_h264() {
        let failing_hw = MockAsyncHwDecoder {
            decode_responses: VecDeque::from([
                Err(crate::codec::CodecError::H264("hw hevc err1".into())),
                Err(crate::codec::CodecError::H264("hw hevc err2".into())),
                Err(crate::codec::CodecError::H264("hw hevc err3".into())),
            ]),
            poll_responses: VecDeque::new(),
        };
        let mut worker = VideoDecodeWorker::new(
            Box::new(failing_hw),
            VideoCodec::H265,
            CodecBackend::FfmpegD3d11va,
            CodecPreference::Auto,
        );
        let (ev_tx, mut ev_rx) = mpsc::channel(8);
        let (cmd_tx, mut cmd_rx) = mpsc::channel(8);
        let frames = AtomicU64::new(0);
        let hevc_pkt = || EncodedVideoInput {
            codec: VideoCodec::H265,
            width: 640,
            height: 360,
            keyframe: true,
            data: bytes::Bytes::from_static(&[0, 0, 0, 1, 0x26, 0x01]),
        };

        worker.decode_packet(hevc_pkt(), &ev_tx, &cmd_tx, &frames);
        worker.decode_packet(hevc_pkt(), &ev_tx, &cmd_tx, &frames);
        worker.decode_packet(hevc_pkt(), &ev_tx, &cmd_tx, &frames);

        assert_eq!(worker.active_codec, VideoCodec::H265);
        assert_eq!(worker.backend, CodecBackend::FfmpegSoftware);
        assert!(!worker.h265_fallback_requested);
        assert!(matches!(
            ev_rx.try_recv(),
            Ok(ViewerEvent::DecoderChanged("SW: FFmpeg"))
        ));
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(ViewerCommand::SendControl(ControlMsg::RequestKeyframe))
        ));
    }

    #[tokio::test]
    async fn prewarmed_decoder_drops_cleanly_and_attaches_to_decode_frames() {
        use crate::codec::{EncoderConfig, OpenH264Encoder, VideoEncoder};

        // 1. Abandoned prewarmed decoder (e.g. connect failed) exits its OS thread cleanly on Drop.
        let mut abandoned = PrewarmedDecoder::spawn(VideoCodec::H264, CodecPreference::SoftwareOnly);
        let label = abandoned.init_rx.take().unwrap().await.unwrap().unwrap();
        assert!(label.starts_with("SW: "), "got {label}");
        let thread = abandoned.thread.take().unwrap();
        drop(abandoned);
        tokio::task::spawn_blocking(move || thread.join().unwrap())
            .await
            .unwrap();

        // 2. Attached prewarmed decoder resolves label immediately and decodes frames.
        let mut enc = OpenH264Encoder::new(EncoderConfig {
            preference: CodecPreference::SoftwareOnly,
            ..Default::default()
        });
        let sample = BgraFrame::from_tight(160, 90, vec![0x44; 160 * 90 * 4]).unwrap();
        let pkt = enc.encode(&sample, true).unwrap().unwrap();

        let prewarm = PrewarmedDecoder::spawn(VideoCodec::H264, CodecPreference::SoftwareOnly);
        let (raw_tx, raw_rx) = std::sync::mpsc::sync_channel(4);
        let (ev_tx, mut ev_rx) = mpsc::channel(8);
        let (cmd_tx, _cmd_rx) = mpsc::channel(8);
        let frames = Arc::new(AtomicU64::new(0));
        let (label_rx, handle) = prewarm.attach(DecodeLoopParams {
            raw_nal_rx: raw_rx,
            event_tx: ev_tx,
            cmd_tx,
            frames_decoded: Arc::clone(&frames),
        });
        let attached_label = label_rx.await.unwrap().unwrap();
        assert!(attached_label.starts_with("SW: "), "got {attached_label}");
        raw_tx
            .send(DecodeWorkItem::Packet(EncodedVideoInput {
                codec: pkt.codec,
                width: pkt.width,
                height: pkt.height,
                keyframe: pkt.keyframe,
                data: pkt.data,
            }))
            .unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(3), ev_rx.recv())
            .await
            .expect("decoded frame should arrive")
            .expect("event channel open");
        assert!(matches!(ev, ViewerEvent::Frame(f) if (f.width, f.height) == (160, 90)));
        assert_eq!(frames.load(Ordering::Relaxed), 1);
        drop(raw_tx);
        tokio::task::spawn_blocking(move || handle.join().unwrap())
            .await
            .unwrap();
    }

    #[test]
    fn video_decode_worker_prepare_codec_preswitches_before_first_packet() {
        let hevc_dec = MockAsyncHwDecoder {
            decode_responses: VecDeque::new(),
            poll_responses: VecDeque::new(),
        };
        let mut worker = VideoDecodeWorker::new(
            Box::new(hevc_dec),
            VideoCodec::H265,
            CodecBackend::FfmpegSoftware,
            CodecPreference::SoftwareOnly,
        );
        let (ev_tx, mut ev_rx) = mpsc::channel(8);
        let (cmd_tx, _cmd_rx) = mpsc::channel(8);
        let frames = AtomicU64::new(0);

        worker.handle_item(
            DecodeWorkItem::PrepareCodec(VideoCodec::H264),
            &ev_tx,
            &cmd_tx,
            &frames,
        );
        assert_eq!(worker.active_codec, VideoCodec::H264);
        assert!(matches!(
            ev_rx.try_recv(),
            Ok(ViewerEvent::VideoCodecChanged(VideoCodec::H264))
        ));
        assert!(matches!(ev_rx.try_recv(), Ok(ViewerEvent::DecoderChanged(_))));
        assert!(ev_rx.try_recv().is_err());

        // Re-preparing the already-active codec is a no-op emitting no extra events.
        worker.handle_item(
            DecodeWorkItem::PrepareCodec(VideoCodec::H264),
            &ev_tx,
            &cmd_tx,
            &frames,
        );
        assert!(ev_rx.try_recv().is_err());
    }
}
