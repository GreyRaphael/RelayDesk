use super::*;
use super::pipeline::*;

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
