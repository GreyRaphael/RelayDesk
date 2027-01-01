use super::*;

pub(super) struct EncodedVideoInput {
    pub(super) codec: VideoCodec,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) keyframe: bool,
    pub(super) data: bytes::Bytes,
}

pub(super) enum DecodeWorkItem {
    PrepareCodec(VideoCodec),
    Packet(EncodedVideoInput),
}

/// Stateful H.264 / H.265 decode worker managing asynchronous HW decoders (e.g. Android MediaCodec),
/// dynamic codec switching, steady-state `poll_output()` draining, and transparent fallback.
pub(super) struct VideoDecodeWorker {
    decoder: Box<dyn VideoDecoder>,
    pub(super) active_codec: VideoCodec,
    pub(super) backend: CodecBackend,
    codec_pref: CodecPreference,
    consecutive_errors: u32,
    silent_packets_without_frame: u32,
    stalled_hw_since: Option<Instant>,
    decoded_any: bool,
    hw_pending_since: Option<Instant>,
    last_idr_nal: Option<bytes::Bytes>,
    pub(super) h265_fallback_requested: bool,
    poll_interval: Duration,
    pub(super) stall_fallback_timeout: Duration,
    silent_grace: Duration,
    post_first_poll_cap: Duration,
}

impl VideoDecodeWorker {
    pub(super) fn new(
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

    pub(super) fn needs_async_poll(&self) -> bool {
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

    pub(super) fn poll_async_output(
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

    pub(super) fn handle_item(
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

    pub(super) fn decode_packet(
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
                || (self.active_codec == VideoCodec::H264
                    && crate::codec::is_h264_idr_annex_b(&pkt.data)))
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
                            || (self.active_codec == VideoCodec::H264
                                && crate::codec::is_h264_idr_annex_b(&pkt.data))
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


pub(super) struct DecodeLoopParams {
    pub(super) raw_nal_rx: std::sync::mpsc::Receiver<DecodeWorkItem>,
    pub(super) event_tx: mpsc::Sender<ViewerEvent>,
    pub(super) cmd_tx: mpsc::Sender<ViewerCommand>,
    pub(super) frames_decoded: Arc<AtomicU64>,
}

/// Dedicated OS decode thread pre-spawned alongside network connection handshakes so platform
/// decoder creation (`MediaCodec`, `FFmpeg`, `VA-API`) completes off the critical path
/// while keeping the decoder strictly affine to one OS thread.
pub(super) struct PrewarmedDecoder {
    pub(super) init_rx: Option<tokio::sync::oneshot::Receiver<Result<&'static str, String>>>,
    start_tx: Option<std::sync::mpsc::SyncSender<DecodeLoopParams>>,
    pub(super) thread: Option<std::thread::JoinHandle<()>>,
}

impl PrewarmedDecoder {
    pub(super) fn spawn(initial_codec: VideoCodec, codec_pref: CodecPreference) -> Self {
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

    pub(super) fn attach(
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
pub(super) fn should_request_overflow_idr(last_sent: &mut Option<Instant>, now: Instant) -> bool {
    if last_sent.is_some_and(|t| now.saturating_duration_since(t) < VIEWER_OVERFLOW_IDR_COOLDOWN) {
        return false;
    }
    *last_sent = Some(now);
    true
}
