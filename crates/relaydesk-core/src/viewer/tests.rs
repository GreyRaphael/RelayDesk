use super::*;
use super::decode_worker::*;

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
