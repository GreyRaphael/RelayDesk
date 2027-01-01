use super::*;

type PrewarmedCapturePayload = (Box<dyn ScreenCapturer>, InitialDisplaySnapshot);

pub(super) struct PrewarmedIoMeta {
    pub(super) injector: Box<dyn InputInjector>,
    pub(super) init_dims: (u32, u32),
}

pub(super) struct CaptureStartParams {
    pub(super) ctrl: Arc<CaptureControl>,
    pub(super) target_codec: VideoCodec,
    pub(super) video_tx: mpsc::Sender<WireFrame>,
    pub(super) cap_ctrl_tx: mpsc::Sender<ControlMsg>,
}

#[inline]
pub(super) fn codec_to_u8(codec: VideoCodec) -> u8 {
    match codec {
        VideoCodec::H264 => 0,
        VideoCodec::H265 => 1,
    }
}

#[inline]
pub(super) fn codec_from_u8(v: u8) -> VideoCodec {
    match v {
        1 => VideoCodec::H265,
        _ => VideoCodec::H264,
    }
}

/// Pre-warms BOTH the OS capture/input backend (`create_session_io`) and the video encoder
/// (`create_encoder_for` + `prewarm(w, h)`) in parallel with session network handshakes, keeping
/// COM/GPU encoder handles pinned to the dedicated capture/encode OS thread.
pub(super) struct PrewarmedSession {
    io_meta_task: tokio::task::JoinHandle<Result<PrewarmedIoMeta>>,
    start_tx: Option<std::sync::mpsc::SyncSender<CaptureStartParams>>,
    pub(super) worker_thread: Option<std::thread::JoinHandle<()>>,
    preencoded_idr_ready: Arc<AtomicBool>,
    prewarmed_codec: Arc<AtomicU8>,
}

/// Cap the pre-encoded initial IDR bitrate so fresh WSS relay connections avoid 300-450 KB
/// first-frame bursts during TCP slow start; steady-state quality ramps immediately after frame #1.
const INITIAL_IDR_MAX_BPS: u32 = 1_500_000;

pub(super) struct PrewarmedInitialFrame {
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
    pub(super) fn spawn(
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

    pub(super) fn preencoded_idr_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.preencoded_idr_ready)
    }

    pub(super) fn prewarmed_codec(&self) -> VideoCodec {
        codec_from_u8(self.prewarmed_codec.load(Ordering::Acquire))
    }

    pub(super) async fn await_io_meta(&mut self) -> Result<PrewarmedIoMeta> {
        (&mut self.io_meta_task)
            .await
            .map_err(|e| anyhow::anyhow!("host backend init task failed: {e}"))?
    }

    pub(super) fn attach(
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


pub(super) fn build_display_list(capturer: &dyn ScreenCapturer) -> ControlMsg {
    ControlMsg::DisplayList {
        displays: capturer.displays(),
        active_index: capturer.active_display_index(),
        modes: capturer.available_resolutions(),
        is_headless: capturer.is_headless(),
    }
}

/// Shared lock-free/low-contention control plane between the async host control loop and the
/// blocking capture/encode OS thread (replaces seven separate `Arc<Atomic*>` / `Arc<Mutex<...>>`).
pub(super) struct CaptureControl {
    pub(super) force_idr: AtomicBool,
    preencoded_idr_ready: Arc<AtomicBool>,
    startup_keyframe_seen: AtomicBool,
    pub(super) last_idr_at: Mutex<Option<Instant>>,
    pub(super) target_bitrate: AtomicU32,
    pub(super) target_fps: AtomicU8,
    pub(super) pending_display: AtomicI32,
    pub(super) pending_resolution: Mutex<Option<(u32, u32)>>,
    pub(super) pending_codec: Mutex<Option<VideoCodec>>,
    /// Worst recent video-channel TCP/WSS write latency (`>= VIDEO_SEND_STALL_THRESHOLD_MS`)
    /// observed by the async video TX task; drained by the capture loop to step down bitrate
    /// before `video_tx` overflows even when Ctrl-channel RTT still looks low.
    pub(super) video_send_stall_ms: AtomicU32,
    pub(super) stream_paused: AtomicBool,
    pub(super) stop: AtomicBool,
}

impl CaptureControl {
    /// Minimum interval between peer-requested IDR keyframes so a bursty viewer queue cannot
    /// lock a hardware encoder (e.g. 420 KB IDRs) into an infinite 1 fps keyframe storm.
    pub(super) const PEER_IDR_COOLDOWN: Duration = Duration::from_millis(1500);
    /// Single-frame socket write latency threshold that signals video-channel TCP backpressure.
    const VIDEO_SEND_STALL_THRESHOLD_MS: u32 = 150;

    pub(super) fn new(enc_cfg: EncoderConfig, preencoded_idr_ready: Arc<AtomicBool>) -> Arc<Self> {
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

    pub(super) fn record_video_send_ms(&self, send_ms: u32) {
        if send_ms >= Self::VIDEO_SEND_STALL_THRESHOLD_MS {
            self.video_send_stall_ms
                .fetch_max(send_ms, Ordering::Relaxed);
        }
    }

    pub(super) fn take_video_send_stall_ms(&self) -> u32 {
        self.video_send_stall_ms.swap(0, Ordering::AcqRel)
    }

    pub(super) fn request_keyframe(&self) {
        self.force_idr.store(true, Ordering::Release);
    }

    pub(super) fn mark_idr_emitted(&self, now: Instant) {
        if let Ok(mut guard) = self.last_idr_at.lock() {
            *guard = Some(now);
        }
    }

    /// Deduplicate the viewer's initial pipelined `RequestKeyframe` sent immediately behind
    /// `SessionHello` when the host already pre-encoded an initial IDR, and enforce a cooldown
    /// against repeated peer IDR requests without affecting local display/resolution switches.
    pub(super) fn request_keyframe_from_peer(&self) {
        let _ = self.request_keyframe_from_peer_at(Instant::now());
    }

    pub(super) fn request_keyframe_from_peer_at(&self, now: Instant) -> bool {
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

    pub(super) fn set_paused(&self, paused: bool) {
        self.stream_paused.store(paused, Ordering::Release);
        if !paused {
            self.request_keyframe();
        }
    }

    pub(super) fn select_display(&self, index: u32) {
        self.pending_display.store(index as i32, Ordering::Release);
    }

    pub(super) fn request_resolution(&self, width: u32, height: u32) {
        if let Ok(mut slot) = self.pending_resolution.lock() {
            *slot = Some((width, height));
        }
    }

    pub(super) fn request_codec_switch(&self, codec: VideoCodec) {
        if let Ok(mut slot) = self.pending_codec.lock() {
            *slot = Some(codec);
        }
    }

    pub(super) fn take_pending_codec(&self) -> Option<VideoCodec> {
        self.pending_codec.lock().ok().and_then(|mut slot| slot.take())
    }

    pub(super) fn set_quality(&self, bitrate_bps: u32, max_fps: u8) {
        self.target_bitrate
            .store(bitrate_bps.clamp(250_000, 20_000_000), Ordering::Relaxed);
        if max_fps > 0 {
            self.target_fps
                .store(max_fps.clamp(5, 120), Ordering::Relaxed);
        }
    }

    pub(super) fn request_stop(&self) {
        self.stop.store(true, Ordering::Release);
    }
}

pub(super) struct HostSessionState {
    pub(super) capture: Arc<CaptureControl>,
    pub(super) enc_cfg: EncoderConfig,
    pub(super) video_codec_pref: VideoCodecPreference,
    pub(super) injector: Box<dyn InputInjector>,
    pub(super) clipboard: ClipboardWorker,
    pub(super) file_engine: FileTransferEngine,
    pub(super) term_mgr: HostTerminalManager,
    pub(super) tunnel_mgr: HostTunnelManager,
    pub(super) next_transfer_id: u64,
    pub(super) last_input_notice_at: Option<Instant>,
}

pub(super) struct InitialDisplaySnapshot {
    pub(super) dims: (u32, u32),
    pub(super) is_headless: bool,
    pub(super) display_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RefinementKind {
    /// Immediately flush frames buffered inside an async HW encoder pipeline (e.g. Win10 MFT).
    AsyncDrain,
    /// Feed cached static frames so H.264 rate control lowers QP to razor-sharp text.
    ClarityPass,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FrameOrigin {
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
pub(super) struct StaticRefinementTracker {
    active: bool,
    last_step_at: Option<Instant>,
    drain_attempts: u8,
    emitted_passes: u16,
    no_output_streak: u8,
    small_clarity_streak: u8,
}

impl StaticRefinementTracker {
    pub(super) const ASYNC_DRAIN_PASSES: u8 = 3;
    pub(super) const HW_CLARITY_BUDGET: u16 = 40;
    const SW_CLARITY_BUDGET: u16 = 12;
    pub(super) const MAX_NO_OUTPUT_STREAK: u8 = 6;
    /// Stop static clarity passes early once 2 consecutive packets drop below 2 KB (text already
    /// razor-sharp), preventing 20 fps idle GPU churn and CBR VBV bit-reservoir inflation.
    const CLARITY_CONVERGED_MAX_BYTES: usize = 2048;
    const CLARITY_CONVERGED_STREAK: u8 = 2;
    const DRAIN_INTERVAL: Duration = Duration::from_millis(16);
    const INITIAL_DELAY: Duration = Duration::from_millis(100);
    const MIN_REPEAT_INTERVAL: Duration = Duration::from_millis(33);

    pub(super) fn new() -> Self {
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

    pub(super) fn on_real_frame(&mut self, now: Instant) {
        self.active = true;
        self.last_step_at = Some(now);
        self.drain_attempts = 0;
        self.emitted_passes = 0;
        self.no_output_streak = 0;
        self.small_clarity_streak = 0;
    }

    pub(super) fn reset(&mut self) {
        self.active = false;
        self.last_step_at = None;
        self.drain_attempts = 0;
        self.emitted_passes = 0;
        self.no_output_streak = 0;
        self.small_clarity_streak = 0;
    }

    pub(super) fn next_step(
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

    pub(super) fn on_step_result(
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
pub(super) struct SendBackpressureThrottle {
    cap_bps: Option<u32>,
    last_congestion_at: Option<Instant>,
    last_cut_at: Option<Instant>,
    last_recover_at: Option<Instant>,
    pub(super) last_idr_at: Option<Instant>,
    needs_recovery_idr: bool,
}

impl SendBackpressureThrottle {
    const FLOOR_BPS: u32 = 800_000;
    const CUT_COOLDOWN: Duration = Duration::from_millis(500);
    const IDR_COOLDOWN: Duration = Duration::from_millis(500);
    const RECOVERY_QUIET_WINDOW: Duration = Duration::from_secs(3);
    const RECOVERY_STEP_INTERVAL: Duration = Duration::from_secs(2);

    pub(super) fn new() -> Self {
        Self {
            cap_bps: None,
            last_congestion_at: None,
            last_cut_at: None,
            last_recover_at: None,
            last_idr_at: None,
            needs_recovery_idr: false,
        }
    }

    pub(super) fn on_congestion(&mut self, now: Instant, current_effective_bps: u32) {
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

    pub(super) fn on_drop(&mut self, now: Instant, current_effective_bps: u32) {
        self.needs_recovery_idr = true;
        self.on_congestion(now, current_effective_bps);
    }

    pub(super) fn take_recovery_idr(&mut self, now: Instant, queue_has_room: bool) -> bool {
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

    pub(super) fn effective_bitrate(&mut self, now: Instant, desired_bps: u32) -> u32 {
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
pub(super) struct HwEncoderHealthMonitor {
    cbr_runaway_streak: u8,
    pending_forced_idr_misses: Option<u8>,
}

impl HwEncoderHealthMonitor {
    const CBR_RUNAWAY_MIN_BPS: u64 = 10_000_000;
    const CBR_RUNAWAY_STREAK_LIMIT: u8 = 2;
    const MAX_FORCE_IDR_LAG_MISSES: u8 = 3;

    pub(super) fn new() -> Self {
        Self {
            cbr_runaway_streak: 0,
            pending_forced_idr_misses: None,
        }
    }

    pub(super) fn reset(&mut self) {
        self.cbr_runaway_streak = 0;
        self.pending_forced_idr_misses = None;
    }

    pub(super) fn on_forced_idr_requested(&mut self) {
        self.pending_forced_idr_misses.get_or_insert(0);
    }

    pub(super) fn on_packet_emitted(&mut self, is_keyframe: bool) -> Option<&'static str> {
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

    pub(super) fn on_telemetry_window(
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
