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
    lan::{DirectConnectError, connect_direct_lan_for_mode},
    ws_client::{ServerEndpoint, connect_relay_session_for_mode},
};
use crate::tunnel::{TunnelRuleInfo, ViewerTunnelManager};
use anyhow::Result;
use relaydesk_proto::{
    ControlMsg, DisplayInfo, DisplayResolution, FileConflictPolicy, FileEntry, FileTransferPurpose,
    PROTOCOL_VERSION, SessionMode, WireFrame,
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

mod abr;
mod decode_worker;
#[cfg(test)]
mod tests;

pub use abr::{AbrController, QualityPreset};
use abr::VideoStallWatchdog;
use decode_worker::{
    DecodeLoopParams, DecodeWorkItem, EncodedVideoInput, PrewarmedDecoder,
    should_request_overflow_idr,
};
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
        Self::prepare_managed_for_mode(
            target,
            codec_pref,
            video_codec_pref,
            initial_quality,
            SessionMode::Desktop,
        )
    }

    /// Like [`Self::prepare_managed_with_options`], selecting [`SessionMode::Desktop`] or a
    /// control-only headless mode (`Terminal` / `FileTransfer`, zero video decoder overhead).
    pub fn prepare_managed_for_mode(
        target: ConnectTarget,
        codec_pref: CodecPreference,
        video_codec_pref: VideoCodecPreference,
        initial_quality: QualityPreset,
        mode: SessionMode,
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

                let (disconnect_reason, fatal_rejection) = if mode.uses_video() {
                    let viewer_codecs = supported_viewer_codecs(codec_pref, video_codec_pref);
                    let preferred_codec = viewer_codecs
                        .first()
                        .copied()
                        .unwrap_or(VideoCodec::H264);

                    // Pre-create the OS video decoder (Android MediaCodec / Windows FFmpeg DLL / Linux VA-API)
                    // in parallel with network handshakes so decoder init is hidden behind connect RTT.
                    let prewarmed_decoder = PrewarmedDecoder::spawn(preferred_codec, codec_pref);
                    match connect_target(&target, &viewer_codecs, mode).await {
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
                    }
                } else {
                    match connect_target(&target, &[], mode).await {
                        Ok(transport) => {
                            attempt = 0;
                            let exit = run_viewer_control_only_transport(
                                transport,
                                &channels,
                                &mut cmd_rx,
                            )
                            .await;
                            (exit.reason, exit.fatal)
                        }
                        Err(e) => {
                            if let Some(rejected) = e.downcast_ref::<DirectConnectError>() {
                                (rejected.to_string(), true)
                            } else if e.to_string().contains("v0.9.0+") {
                                (e.to_string(), true)
                            } else {
                                (format!("connect failed: {e}"), false)
                            }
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
        let transport = connect_target(&target, &viewer_codecs, SessionMode::Desktop).await?;
        Ok(Self::start_with_transport_and_decoder(
            transport,
            codec_pref,
            viewer_codecs,
            Some(prewarmed_decoder),
        ))
    }

    /// Establish a single-shot control-only session (`Terminal` / `FileTransfer`) without video.
    pub async fn connect_once_control_only(
        target: ConnectTarget,
        mode: SessionMode,
    ) -> Result<(ViewerHandle, mpsc::Receiver<ViewerEvent>)> {
        anyhow::ensure!(!mode.uses_video(), "expected non-video SessionMode");
        let transport = connect_target(&target, &[], mode).await?;
        Ok(Self::start_control_only_with_transport(transport))
    }

    /// Start a control-only viewer session directly on an established `ctrl` transport.
    pub fn start_control_only_with_transport(
        transport: DualSessionTransport,
    ) -> (ViewerHandle, mpsc::Receiver<ViewerEvent>) {
        let (handle, event_rx, mut cmd_rx, channels) = ViewerDriverChannels::pair();
        tokio::spawn(async move {
            let exit = run_viewer_control_only_transport(transport, &channels, &mut cmd_rx).await;
            channels.closed.store(true, Ordering::Release);
            let _ = channels
                .event_tx
                .send(ViewerEvent::Disconnected(exit.reason))
                .await;
        });
        (handle, event_rx)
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
    mode: SessionMode,
) -> Result<DualSessionTransport> {
    match target {
        ConnectTarget::Relay {
            endpoint,
            auth_token,
            target_device_id,
        } => {
            let api = RelayApiClient::new(endpoint.clone())?;
            connect_relay_or_lan(&api, auth_token, target_device_id, viewer_codecs, mode).await
        }
        ConnectTarget::DirectLan {
            ip,
            port,
            direct_token,
        } => {
            connect_direct_lan_for_mode(
                std::slice::from_ref(ip),
                *port,
                direct_token,
                Duration::from_secs(3),
                mode,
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
    mode: SessionMode,
) -> Result<DualSessionTransport> {
    let session = api
        .create_session_with_options(auth_token, target_device_id, viewer_codecs.to_vec(), mode)
        .await?;
    if !mode.uses_video() && session.mode != mode {
        anyhow::bail!("中继服务器版本过旧，请升级服务端至 v0.9.0+ 以支持无画面终端/文件传输");
    }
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
            connect_direct_lan_for_mode(
                &session.target_lan_addrs,
                port,
                &session.session_token,
                LAN_PROBE_TIMEOUT,
                mode,
            ),
            || {
                connect_relay_session_for_mode(
                    api.endpoint(),
                    &session.session_id,
                    &session.session_token,
                    "viewer",
                    mode,
                )
            },
            head_start,
        )
        .await?;
        match transport.kind {
            TransportKind::LanDirect => {
                info!(%target_device_id, ?mode, "viewer connected via LAN direct");
            }
            TransportKind::RelayWss => {
                info!(%target_device_id, ?mode, "viewer connected via WSS relay");
            }
        }
        Ok(transport)
    } else {
        connect_relay_session_for_mode(
            api.endpoint(),
            &session.session_id,
            &session.session_token,
            "viewer",
            mode,
        )
        .await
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
            dispatch_transfer_events(st.event_tx, Some(&st.clipboard), evs).await;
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
            dispatch_transfer_events(st.event_tx, Some(&st.clipboard), evs).await;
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
            dispatch_transfer_events(st.event_tx, Some(&st.clipboard), evs).await;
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
                dispatch_transfer_events(st.event_tx, Some(&st.clipboard), evs).await;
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
    let Some(video_ch) = transport.video else {
        return TransportExit::fatal("desktop session missing video channel");
    };
    let mut video_rx = video_ch.rx;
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

/// Lightweight viewer session driver for `Terminal` / `FileTransfer` modes: never initializes
/// a video decoder (no `relaydesk_ffdec.dll` / MediaCodec / VA-API), video receive task, clipboard
/// worker, ABR controller, or stall watchdog.
async fn run_viewer_control_only_transport(
    transport: DualSessionTransport,
    channels: &ViewerDriverChannels,
    cmd_rx: &mut mpsc::Receiver<ViewerCommand>,
) -> TransportExit {
    let event_tx = &channels.event_tx;
    let closed = &channels.closed;
    let kind = transport.kind;
    let mut ctrl_tx = transport.ctrl.tx;
    let mut ctrl_rx = transport.ctrl.rx;

    if let Err(e) = ctrl_tx
        .send(&WireFrame::Control(ControlMsg::SessionHello {
            protocol_version: PROTOCOL_VERSION,
            width: 0,
            height: 0,
            hostname: String::new(),
            os: std::env::consts::OS.to_string(),
            supported_codecs: Vec::new(),
        }))
        .await
    {
        return TransportExit::recoverable(format!("handshake failed: {e}"));
    }

    let rtt_ms = Arc::new(AtomicU64::new(0));
    let mut ping_tick = tokio::time::interval(Duration::from_secs(2));
    let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
    let mut file_engine = FileTransferEngine::new_viewer();
    let mut next_transfer_id: u64 = 1;
    let mut silent_mkdir_parents: HashMap<String, usize> = HashMap::new();
    let (tunnel_ctrl_tx, mut tunnel_ctrl_rx) = mpsc::channel::<ControlMsg>(128);
    let (mut tunnel_mgr, mut tunnel_accept_rx) = ViewerTunnelManager::new(tunnel_ctrl_tx);
    let mut tunnel_ctrl_open = true;

    let exit = loop {
        if closed.load(Ordering::Acquire) {
            break TransportExit::recoverable("disconnected by user");
        }
        tokio::select! {
            biased;
            Some(cmd) = cmd_rx.recv() => {
                let ok = match cmd {
                    ViewerCommand::SendControl(msg) => {
                        ctrl_tx.send(&WireFrame::Control(msg)).await.is_ok()
                    }
                    ViewerCommand::SetQualityPreset(_) => true,
                    ViewerCommand::UploadPath { local_path, remote_dest_dir, conflict } => {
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
                        dispatch_transfer_events(event_tx, None, evs).await;
                        let mut sent_ok = true;
                        for m in msgs {
                            if let ControlMsg::FileMkdirRequest { path } = &m {
                                record_silent_mkdir(&mut silent_mkdir_parents, path);
                            }
                            if ctrl_tx.send(&WireFrame::Control(m)).await.is_err() {
                                sent_ok = false;
                                break;
                            }
                        }
                        sent_ok
                    }
                    ViewerCommand::DownloadPath { remote_path, local_dest_dir, conflict } => {
                        next_transfer_id += 1;
                        let id = next_transfer_id;
                        let display_name = remote_path
                            .rsplit(['/', '\\'])
                            .next()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&remote_path)
                            .to_string();
                        file_engine.register_download_dest_with_name(id, local_dest_dir, display_name);
                        let req = ControlMsg::FileDownloadRequest {
                            remote_path,
                            transfer_id: id,
                            conflict,
                        };
                        ctrl_tx.send(&WireFrame::Control(req)).await.is_ok()
                    }
                    ViewerCommand::CancelTransfer(id) => {
                        let (msgs, evs) = file_engine.cancel_and_pump(id);
                        dispatch_transfer_events(event_tx, None, evs).await;
                        let mut sent_ok = true;
                        for m in msgs {
                            if ctrl_tx.send(&WireFrame::Control(m)).await.is_err() {
                                sent_ok = false;
                                break;
                            }
                        }
                        sent_ok
                    }
                    ViewerCommand::AddTunnel { local_port, target_host, target_port } => {
                        match tunnel_mgr.add_rule(local_port, target_host, target_port).await {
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
                        true
                    }
                    ViewerCommand::RemoveTunnel(rule_id) => {
                        tunnel_mgr.remove_rule(rule_id);
                        let _ = event_tx
                            .send(ViewerEvent::TunnelsUpdated(tunnel_mgr.snapshot()))
                            .await;
                        true
                    }
                };
                if !ok {
                    break TransportExit::recoverable("control send failed");
                }
            }
            incoming = ctrl_rx.recv() => {
                match incoming {
                    Ok(Some(WireFrame::Control(msg))) => match msg {
                        ControlMsg::SessionHello { protocol_version, hostname, os, .. } => {
                            if protocol_version != PROTOCOL_VERSION {
                                break TransportExit::fatal(format!(
                                    "protocol version mismatch (host v{protocol_version}, viewer v{PROTOCOL_VERSION}); please upgrade RelayDesk on both sides"
                                ));
                            }
                            let _ = event_tx
                                .send(ViewerEvent::Connected {
                                    transport: kind,
                                    hostname,
                                    os,
                                    width: 0,
                                    height: 0,
                                    decoder_backend: "",
                                    video_codec: VideoCodec::H264,
                                })
                                .await;
                        }
                        ControlMsg::FileListResponse { path, parent, entries, error } => {
                            if !(consume_silent_mkdir(&mut silent_mkdir_parents, &path) && error.is_none()) {
                                let _ = event_tx
                                    .send(ViewerEvent::FileList { path, parent, entries, error })
                                    .await;
                            }
                        }
                        msg @ (ControlMsg::FileTransferStart { .. }
                        | ControlMsg::FileTransferChunk { .. }
                        | ControlMsg::FileTransferAck { .. }
                        | ControlMsg::FileTransferFinish { .. }
                        | ControlMsg::FileTransferCancel { .. }) => {
                            let (replies, evs) = file_engine.handle_message(msg);
                            dispatch_transfer_events(event_tx, None, evs).await;
                            let mut failed = false;
                            for r in replies {
                                if ctrl_tx.send(&WireFrame::Control(r)).await.is_err() {
                                    failed = true;
                                    break;
                                }
                            }
                            if failed {
                                break TransportExit::recoverable("control send failed");
                            }
                        }
                        ControlMsg::TerminalOutput { id, data } => {
                            let _ = event_tx
                                .send(ViewerEvent::TerminalOutput { id, data })
                                .await;
                        }
                        ControlMsg::TerminalClosed { id, exit_code, error } => {
                            let _ = event_tx
                                .send(ViewerEvent::TerminalClosed { id, exit_code, error })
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
                            rtt_ms.store(now_ms().saturating_sub(sent_ms), Ordering::Relaxed);
                        }
                        ControlMsg::HostNotice { message } => {
                            let _ = event_tx.try_send(ViewerEvent::Notice(message));
                        }
                        _ => {}
                    },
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
                let _ = event_tx.try_send(ViewerEvent::Stats {
                    fps: 0.0,
                    rtt_ms: rtt_ms.load(Ordering::Relaxed),
                    kbps: 0,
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
                    break TransportExit::recoverable("control send failed");
                }
            }
        }
    };

    if let Ok(mut q) = channels.pending_releases.lock() {
        q.clear();
    }
    ctrl_tx.close().await;
    exit
}

async fn dispatch_transfer_events(
    event_tx: &mpsc::Sender<ViewerEvent>,
    clipboard: Option<&ClipboardWorker>,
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
                if let Some(clipboard) = clipboard {
                    let count = paths.len();
                    clipboard.apply_files(paths);
                    let _ = event_tx.try_send(ViewerEvent::Notice(format!(
                        "{count} clipboard file(s) ready to paste (Ctrl+V)"
                    )));
                }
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
