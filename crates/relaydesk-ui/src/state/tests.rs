use super::*;
use std::collections::VecDeque;
use std::time::Instant;

#[test]
fn random_lan_pin_is_six_digits_and_varies() {
    let mut seen = std::collections::HashSet::new();
    for _ in 0..32 {
        let pin = random_6_digit_pin();
        assert_eq!(pin.len(), 6);
        assert!(pin.bytes().all(|b| b.is_ascii_digit()));
        let num: u32 = pin.parse().expect("numeric PIN");
        assert!((100_000..=999_999).contains(&num));
        seen.insert(pin);
    }
    assert!(seen.len() > 25, "CSPRNG PINs should be well distributed");
}

#[test]
fn merge_wayland_restore_token_preserves_backend_token() {
    let mut cfg = AppConfig {
        wayland_restore_token: None,
        ..Default::default()
    };
    merge_wayland_restore_token(&mut cfg, Some("tok-fresh".into()));
    assert_eq!(cfg.wayland_restore_token.as_deref(), Some("tok-fresh"));
    merge_wayland_restore_token(&mut cfg, None);
    assert_eq!(cfg.wayland_restore_token.as_deref(), Some("tok-fresh"));
}

#[test]
fn detects_http_unauthorized_errors_in_chain() {
    let e1 = anyhow::anyhow!("HTTP 401").context("list_devices request failed");
    let e2 = anyhow::anyhow!("HTTP 401: token expired").context("list_devices request failed");
    let e3 = anyhow::anyhow!("HTTP 500: boom").context("list_devices request failed");
    assert!(is_http_unauthorized_error(&e1));
    assert!(is_http_unauthorized_error(&e2));
    assert!(!is_http_unauthorized_error(&e3));
}

#[test]
fn clear_saved_lan_pin_clears_matching_entry_only() {
    let mut cfg = AppConfig::default();
    cfg.record_connection(
        "lan:1.2.3.4:21121".into(),
        "Host A".into(),
        "linux".into(),
        SavedDeviceKind::DirectLan {
            ip: "1.2.3.4".into(),
            port: 21121,
            pin: "123456".into(),
        },
    );
    cfg.record_connection(
        "lan:5.6.7.8:21121".into(),
        "Host B".into(),
        "linux".into(),
        SavedDeviceKind::DirectLan {
            ip: "5.6.7.8".into(),
            port: 21121,
            pin: "654321".into(),
        },
    );
    assert!(clear_saved_lan_pin(&mut cfg, "lan:1.2.3.4:21121"));
    assert!(!clear_saved_lan_pin(&mut cfg, "lan:1.2.3.4:21121"));
    let pin_a = match &cfg.saved_devices.iter().find(|d| d.key == "lan:1.2.3.4:21121").unwrap().kind {
        SavedDeviceKind::DirectLan { pin, .. } => pin.as_str(),
        _ => panic!("wrong kind"),
    };
    let pin_b = match &cfg.saved_devices.iter().find(|d| d.key == "lan:5.6.7.8:21121").unwrap().kind {
        SavedDeviceKind::DirectLan { pin, .. } => pin.as_str(),
        _ => panic!("wrong kind"),
    };
    assert_eq!(pin_a, "");
    assert_eq!(pin_b, "654321");
}

#[test]
fn backfill_saved_device_os_fills_empty_lan_records_only() {
    let mut cfg = AppConfig::default();
    cfg.record_connection(
        "lan:192.168.1.10:21121".into(),
        "Win10".into(),
        String::new(),
        SavedDeviceKind::DirectLan {
            ip: "192.168.1.10".into(),
            port: 21121,
            pin: "123456".into(),
        },
    );
    cfg.record_connection(
        "lan:192.168.1.11:21121".into(),
        "Linux".into(),
        "linux".into(),
        SavedDeviceKind::DirectLan {
            ip: "192.168.1.11".into(),
            port: 21121,
            pin: "654321".into(),
        },
    );
    let peers = vec![
        DiscoveredLanPeer {
            device_id: "d1".into(),
            name: "Win10".into(),
            os: "windows".into(),
            ip: "192.168.1.10".into(),
            direct_port: 21121,
            pin_configured: true,
        },
        DiscoveredLanPeer {
            device_id: "d2".into(),
            name: "Linux".into(),
            os: "windows".into(),
            ip: "192.168.1.11".into(),
            direct_port: 21121,
            pin_configured: true,
        },
    ];
    assert!(backfill_saved_device_os(&mut cfg, &peers));
    assert!(!backfill_saved_device_os(&mut cfg, &peers));
    assert_eq!(
        cfg.saved_devices
            .iter()
            .find(|d| d.key == "lan:192.168.1.10:21121")
            .unwrap()
            .os,
        "windows"
    );
    assert_eq!(
        cfg.saved_devices
            .iter()
            .find(|d| d.key == "lan:192.168.1.11:21121")
            .unwrap()
            .os,
        "linux"
    );
}

#[test]
fn prune_transfers_keeps_all_active_items() {
    let mut list = Vec::new();
    for i in 0..2 {
        list.push(TransferItem {
            id: i,
            name: format!("active-{i}"),
            done_bytes: 5,
            total_bytes: 10,
            is_upload: true,
            finished: None,
        });
    }
    for i in 2..24 {
        list.push(TransferItem {
            id: i,
            name: format!("done-{i}"),
            done_bytes: 10,
            total_bytes: 10,
            is_upload: true,
            finished: Some((true, "ok".into())),
        });
    }
    prune_transfers(&mut list, 20);
    assert_eq!(list.len(), 20);
    assert!(list.iter().any(|t| t.id == 0));
    assert!(list.iter().any(|t| t.id == 1));
    assert!(!list.iter().any(|t| t.id == 23));
}

#[test]
fn truncate_terminal_history_preserves_utf8_and_ansi_boundaries() {
    let s = "中".repeat(40);
    let mut buf = s.as_bytes().to_vec();
    truncate_terminal_history(&mut buf, 10);
    assert!(std::str::from_utf8(&buf).is_ok());

    let mut csi = b"AAAAAA\x1b[38;5;196mOK".to_vec();
    truncate_terminal_history(&mut csi, 7);
    assert_eq!(csi, b"OK");

    let mut osc = b"AAAA\x1b]0;title\x07OK".to_vec();
    truncate_terminal_history(&mut osc, 6);
    assert_eq!(osc, b"OK");

    // Regression: `drop_n` directly between `ESC` and `[` (CSI) or `]` (OSC) must not panic
    // or treat `[` (0x5B) as a CSI final byte.
    let mut split_csi = b"AAA\x1b[31mhello".to_vec();
    // len=13, max=9 => drop_n=4, landing right on `[` after `ESC` at index 3.
    truncate_terminal_history(&mut split_csi, 9);
    assert_eq!(split_csi, b"hello");

    let mut split_osc = b"AAA\x1b]0;title\x07hello".to_vec();
    // len=18, max=14 => drop_n=4, landing right on `]` after `ESC` at index 3.
    truncate_terminal_history(&mut split_osc, 14);
    assert_eq!(split_osc, b"hello");

    let mut trailing_csi = b"AAA\x1b[".to_vec();
    // len=5, max=1 => drop_n=4, landing on `[` with body_start == len.
    truncate_terminal_history(&mut trailing_csi, 1);
    assert!(trailing_csi.is_empty());
}

#[test]
fn refresh_devices_discards_stale_response_after_sign_out_and_handles_401() {
    use nsh_core::element::Os;
    use nsh_engine::EngineConfig;
    use nsh_testing::Headless;
    use std::sync::{Mutex, mpsc};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let _guard = crate::tests::test_config_lock();
    let dir = crate::tests::reset_isolated_test_config_dir("auth-race");

    let rt = tokio::runtime::Runtime::new().unwrap();
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let addr = listener.local_addr().unwrap();

    let (req1_seen_tx, req1_seen_rx) = mpsc::channel::<()>();
    let (req1_release_tx, req1_release_rx) = tokio::sync::oneshot::channel::<()>();
    let (req1_sent_tx, req1_sent_rx) = mpsc::channel::<()>();

    let srv_handle = std::thread::spawn(move || {
        rt.block_on(async move {
            // Request 1: held until after `sign_out()` completes, then replies 200 OK.
            let (mut sock1, _) = listener.accept().await.expect("accepts req1");
            let mut buf = [0u8; 1024];
            let _ = sock1.read(&mut buf).await;
            let _ = req1_seen_tx.send(());
            let _ = req1_release_rx.await;
            let body = r#"{"devices":[{"device_id":"d1","name":"GhostPC","os":"linux","online":true,"lan_addrs":[],"direct_port":21121,"last_seen_ms":0}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock1.write_all(resp.as_bytes()).await;
            let _ = sock1.flush().await;
            let _ = req1_sent_tx.send(());

            // Request 2: replies HTTP 401 Unauthorized.
            let (mut sock2, _) = listener.accept().await.expect("accepts req2");
            let _ = sock2.read(&mut buf).await;
            let body2 = "expired";
            let resp2 = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body2}",
                body2.len()
            );
            let _ = sock2.write_all(resp2.as_bytes()).await;
            let _ = sock2.flush().await;
        });
    });

    let cfg_path = dir.join("config.json");
    let init_cfg = AppConfig {
        server_host: addr.to_string(),
        use_tls: false,
        // Start signed out so `AppState::init()` does not issue an extra background request.
        auth_token: None,
        ..Default::default()
    };
    init_cfg.save(&cfg_path).unwrap();

    static OBS: Mutex<Option<(bool, usize, Option<String>)>> = Mutex::new(None);
    static TEST_PATH: Mutex<Option<String>> = Mutex::new(None);
    static SIGNED_OUT_TX: Mutex<Option<mpsc::Sender<()>>> = Mutex::new(None);

    let (signed_out_tx, signed_out_rx) = mpsc::channel::<()>();
    *OBS.lock().unwrap() = None;
    *TEST_PATH.lock().unwrap() = Some(cfg_path.display().to_string());
    *SIGNED_OUT_TX.lock().unwrap() = Some(signed_out_tx);

    #[component]
    fn AuthHarness() -> impl IntoElement {
        let st = AppState::init();
        let p = std::path::PathBuf::from(TEST_PATH.lock().unwrap().clone().unwrap());
        st.config_path.set(p.clone());
        st.set_config(AppConfig::load_or_default(&p));
        let st_obs = st.clone();
        effect(move || {
            let signed_in = st_obs.is_signed_in();
            let dev_len = st_obs.devices.get().len();
            let toast = st_obs.toast.get();
            *OBS.lock().unwrap() = Some((signed_in, dev_len, toast));
        });
        let st_stale = st.clone();
        let st_401 = st.clone();
        let st_toast = st.clone();
        view()
            .flex_1()
            .child(text(move || st_toast.toast.get().unwrap_or_default()))
            .child(
                view()
                    .role(AccessibilityRole::Button)
                    .on_press(move |_: &PressEvent| {
                        st_stale.update_config(|c| c.auth_token = Some("tok-1".into()));
                        st_stale.refresh_devices();
                        st_stale.sign_out();
                        if let Some(tx) = SIGNED_OUT_TX.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                    })
                    .child(text("start-stale-refresh")),
            )
            .child(
                view()
                    .role(AccessibilityRole::Button)
                    .on_press(move |_: &PressEvent| {
                        st_401.update_config(|c| c.auth_token = Some("expired".into()));
                        st_401.refresh_devices();
                    })
                    .child(text("reauth-401")),
            )
    }

    let mut cfg = EngineConfig::new(nsh_testing::windowed_root::<AuthHarness>());
    cfg.environment.os = Os::Linux;
    let mut app = Headless::start(cfg).expect("headless starts");
    app.wait_for("start-stale-refresh").unwrap();

    // 1. Trigger refresh_devices + immediate sign_out; only release the 200 OK after both
    //    the server has received request #1 and sign_out() has finished.
    app.press("start-stale-refresh").unwrap();
    signed_out_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("sign_out completed");
    req1_seen_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("mock server received req1");
    let _ = req1_release_tx.send(());
    req1_sent_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("mock server sent stale 200 OK");
    // Yield briefly on the engine loop so the stale async task finishes processing.
    let deadline = Instant::now() + Duration::from_millis(400);
    while Instant::now() < deadline {
        app.wait_for("start-stale-refresh").unwrap();
        if OBS.lock().unwrap().as_ref().is_some_and(|o| o.1 > 0) {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let (signed_in, dev_len, _) = OBS.lock().unwrap().clone().unwrap();
    assert!(!signed_in);
    assert_eq!(dev_len, 0, "stale refresh_devices must not repopulate after sign_out");

    // 2. HTTP 401 clears token & devices automatically and emits session-expired toast.
    app.press("reauth-401").unwrap();
    app.wait_for("登录已过期，请重新登录中继服务器")
        .unwrap_or_else(|_| panic!("expected 401 expired toast; obs={:?}", *OBS.lock().unwrap()));
    let (signed_in2, dev_len2, toast2) = OBS.lock().unwrap().clone().unwrap();
    assert!(!signed_in2, "HTTP 401 must clear auth_token");
    assert_eq!(dev_len2, 0);
    assert_eq!(toast2.as_deref(), Some("登录已过期，请重新登录中继服务器"));

    let _ = srv_handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn commit_device_name_auto_saves_rejects_empty_and_toast_seq_advances() {
    use nsh_core::element::Os;
    use nsh_engine::EngineConfig;
    use nsh_testing::Headless;
    use std::sync::Mutex;

    let _guard = crate::tests::test_config_lock();
    let dir = crate::tests::reset_isolated_test_config_dir("settings-val");
    let cfg_path = dir.join("config.json");

    type SettingsValObs = (String, String, bool, u64, Option<String>);
    static PATH_SLOT: Mutex<Option<String>> = Mutex::new(None);
    static CHECK_OBS: Mutex<Option<SettingsValObs>> = Mutex::new(None);

    #[component]
    fn SettingsValHarness() -> impl IntoElement {
        let st = AppState::init();
        let p = std::path::PathBuf::from(PATH_SLOT.lock().unwrap().clone().unwrap());
        st.config_path.set(p);
        st.set_config(AppConfig::default());

        // 1. Blank device name is rejected, reverts input, and preserves saved name.
        let orig_name = st.get_config_untracked().device_name;
        st.device_name_input.set("   ".to_string());
        assert!(!st.commit_device_name(true));
        assert_eq!(st.get_config_untracked().device_name, orig_name);
        assert_eq!(st.device_name_input.get_untracked(), orig_name);
        assert_eq!(st.toast.get_untracked().as_deref(), Some("设备名称不能为空"));

        // 2. Valid trimmed name persists immediately on commit.
        st.device_name_input.set("  Workstation-01  ".to_string());
        assert!(st.commit_device_name(true));
        assert_eq!(st.get_config_untracked().device_name, "Workstation-01");
        assert_eq!(st.device_name_input.get_untracked(), "Workstation-01");
        assert!(!st.is_device_name_dirty_untracked());

        // 3. Closing Settings auto-commits a pending edited device name.
        st.settings_open.set(true);
        st.device_name_input.set("Office-Box".to_string());
        st.close_settings();
        assert!(!st.settings_open.get_untracked());
        assert_eq!(st.get_config_untracked().device_name, "Office-Box");

        // 4. Repeated identical toasts increment generation counter monotonically.
        let g0 = st.toast_gen.get();
        st.show_toast("same");
        let g1 = st.toast_gen.get();
        st.show_toast("other");
        st.show_toast("same");
        let g3 = st.toast_gen.get();
        assert_eq!(g1, g0 + 1);
        assert_eq!(g3, g0 + 3);

        *CHECK_OBS.lock().unwrap() = Some((
            st.get_config_untracked().device_name,
            st.device_name_input.get_untracked(),
            st.settings_open.get_untracked(),
            g3 - g0,
            st.toast.get_untracked(),
        ));
        view().flex_1().child(text("settings-val-done"))
    }

    *PATH_SLOT.lock().unwrap() = Some(cfg_path.display().to_string());
    let mut cfg = EngineConfig::new(nsh_testing::windowed_root::<SettingsValHarness>());
    cfg.environment.os = Os::Linux;
    let mut app = Headless::start(cfg).expect("headless starts");
    app.wait_for("settings-val-done").expect("component mounted");
    let obs = CHECK_OBS.lock().unwrap().clone().expect("assertions ran");
    assert_eq!(obs.0, "Office-Box");
    assert_eq!(obs.1, "Office-Box");
    assert!(!obs.2);
    assert_eq!(obs.3, 3);
    assert_eq!(obs.4.as_deref(), Some("same"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn failed_duplicate_upload_enqueue_preserves_in_flight_staged_file() {
    let mut staged: HashMap<String, VecDeque<PathBuf>> = HashMap::new();
    let mut removed: Vec<PathBuf> = Vec::new();
    let p1 = PathBuf::from("/tmp/relaydesk-upload/sub1/photo.jpg");
    let p2 = PathBuf::from("/tmp/relaydesk-upload/sub2/photo.jpg");

    // Upload #1 enqueues successfully and is registered.
    apply_temp_upload_enqueue(
        &mut staged,
        false,
        true,
        "photo.jpg".into(),
        p1.clone(),
        |p| removed.push(p),
    );
    // Duplicate filename upload #2 fails `upload_path` (`enqueued == false`).
    apply_temp_upload_enqueue(
        &mut staged,
        false,
        false,
        "photo.jpg".into(),
        p2.clone(),
        |p| removed.push(p),
    );

    assert_eq!(removed, vec![p2], "only failed upload #2 may be deleted");
    assert_eq!(
        staged.get("photo.jpg").map(|q| q.iter().cloned().collect::<Vec<_>>()),
        Some(vec![p1]),
        "in-flight upload #1 must remain registered"
    );
}

#[test]
fn reconnect_cleans_staged_uploads_and_fails_only_in_flight_transfers() {
    let mut staged: HashMap<String, VecDeque<PathBuf>> = HashMap::new();
    let p1 = PathBuf::from("/tmp/relaydesk-upload/a/file1.bin");
    let p2 = PathBuf::from("/tmp/relaydesk-upload/b/file2.bin");
    staged.entry("file1.bin".into()).or_default().push_back(p1.clone());
    staged.entry("file2.bin".into()).or_default().push_back(p2.clone());

    let mut transfers = vec![
        TransferItem {
            id: 1,
            name: "file1.bin".into(),
            done_bytes: 50,
            total_bytes: 100,
            is_upload: true,
            finished: None,
        },
        TransferItem {
            id: 2,
            name: "already-done.txt".into(),
            done_bytes: 10,
            total_bytes: 10,
            is_upload: false,
            finished: Some((true, "ok".into())),
        },
    ];

    let drained = reset_transfers_for_disconnect(&mut staged, &mut transfers, "timeout");
    assert!(staged.is_empty());
    assert_eq!(drained.len(), 2);
    assert!(drained.contains(&p1) && drained.contains(&p2));
    assert_eq!(
        transfers[0].finished,
        Some((false, "连接已中断 (timeout)".into()))
    );
    assert_eq!(transfers[1].finished, Some((true, "ok".into())));
}

#[test]
fn should_pause_stream_for_background_tabs_and_full_terminal() {
    assert!(!should_pause_stream_for(Some(1), 1, TerminalMode::Closed));
    assert!(!should_pause_stream_for(Some(1), 1, TerminalMode::Split));
    assert!(should_pause_stream_for(Some(1), 1, TerminalMode::Full));
    assert!(should_pause_stream_for(Some(2), 1, TerminalMode::Closed));
    assert!(should_pause_stream_for(Some(2), 1, TerminalMode::Split));
    assert!(should_pause_stream_for(None, 1, TerminalMode::Closed));
}

#[test]
fn sweep_stale_upload_dirs_removes_only_expired_entries() {
    let base = std::env::temp_dir().join(format!("relaydesk-sweep-{}", std::process::id()));
    let outside = std::env::temp_dir().join(format!("relaydesk-sweep-outside-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&outside);
    let old_dir = base.join("old-job");
    std::fs::create_dir_all(&old_dir).unwrap();
    std::fs::write(old_dir.join("a.bin"), b"123").unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let outside_file = outside.join("keep.txt");
    std::fs::write(&outside_file, b"keep").unwrap();
    #[cfg(unix)]
    let link_path = base.join("old-link");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link_path).unwrap();
    std::thread::sleep(Duration::from_millis(60));
    let fresh_dir = base.join("fresh-job");
    std::fs::create_dir_all(&fresh_dir).unwrap();
    std::fs::write(fresh_dir.join("b.bin"), b"456").unwrap();

    let removed = sweep_stale_upload_dirs(&base, Duration::from_millis(40));
    assert_eq!(removed, 1);
    assert!(!old_dir.exists());
    assert!(fresh_dir.exists());
    assert!(outside_file.exists(), "sweep must not follow symlinks");
    #[cfg(unix)]
    assert!(link_path.symlink_metadata().is_ok(), "sweep must skip symlinks");
    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&outside);
}

#[test]
fn config_switch_syncs_clean_inputs_preserves_dirty_and_falls_back_on_stop() {
    use nsh_core::element::Os;
    use nsh_engine::EngineConfig;
    use nsh_testing::Headless;

    let _guard = crate::tests::test_config_lock();
    let dir = crate::tests::reset_isolated_test_config_dir("cfg-switch");
    let local_path = dir.join("local.json");
    let svc_path = dir.join("service.json");

    static PATHS: std::sync::Mutex<Option<(String, String)>> = std::sync::Mutex::new(None);
    *PATHS.lock().unwrap() = Some((
        local_path.display().to_string(),
        svc_path.display().to_string(),
    ));

    #[component]
    fn CfgSwitchHarness() -> impl IntoElement {
        let st = AppState::init();
        let (lp, sp) = PATHS.lock().unwrap().clone().unwrap();
        let local_p = PathBuf::from(lp);
        let svc_p = PathBuf::from(sp);

        let local_cfg = AppConfig {
            device_name: "LocalPC".into(),
            server_host: "local.example.com".into(),
            direct_token: Some("111111".into()),
            ..Default::default()
        };
        local_cfg.save(&local_p).unwrap();

        let svc_cfg = AppConfig {
            device_name: "ServicePC".into(),
            server_host: "svc.example.com".into(),
            direct_token: Some("222222".into()),
            dark_mode: !local_cfg.dark_mode,
            ..Default::default()
        };
        svc_cfg.save(&svc_p).unwrap();

        st.config_path.set(local_p.clone());
        st.set_config(local_cfg.clone());
        st.sync_inputs_from_config(&local_cfg);

        // 1. Clean state -> switching to service config syncs all inputs.
        st.apply_host_poll_result(
            HostStatus::Running {
                direct_port: 21121,
                relay_connected: true,
                active_sessions: 0,
            },
            true,
            Some((svc_p.clone(), svc_cfg.clone())),
        );
        assert_eq!(st.config_path.get_untracked(), svc_p);
        assert!(st.service_running.get_untracked());
        assert_eq!(st.device_name_input.get_untracked(), "ServicePC");
        assert_eq!(st.server_input.get_untracked(), "svc.example.com");
        assert_eq!(
            st.get_config_untracked().direct_token.as_deref(),
            Some("222222")
        );
        assert_eq!(st.dark_mode.get_untracked(), svc_cfg.dark_mode);

        // 2. Dirty state -> service stop falls back to local path, keeps unsaved edits, warns.
        st.device_name_input.set("MyUnsavedEdit".into());
        st.apply_host_poll_result(
            HostStatus::Stopped,
            false,
            Some((local_p.clone(), local_cfg)),
        );
        assert_eq!(st.config_path.get_untracked(), local_p);
        assert!(!st.service_running.get_untracked());
        assert_eq!(st.device_name_input.get_untracked(), "MyUnsavedEdit");
        assert_eq!(
            st.toast.get_untracked().as_deref(),
            Some("检测到配置文件已切换，保留当前未保存的设置编辑")
        );
        text("cfg-switch-ok")
    }

    let mut cfg = EngineConfig::new(nsh_testing::windowed_root::<CfgSwitchHarness>());
    cfg.environment.os = Os::Linux;
    let mut app = Headless::start(cfg).expect("headless starts");
    app.wait_for("cfg-switch-ok").unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn session_owner_disposes_on_close_without_panic() {
    use nsh_core::element::Os;
    use nsh_engine::EngineConfig;
    use nsh_testing::Headless;

    let _guard = crate::tests::test_config_lock();
    let dir = crate::tests::reset_isolated_test_config_dir("session-owner");
    static CLOSED_OK: std::sync::Mutex<Option<bool>> = std::sync::Mutex::new(None);
    *CLOSED_OK.lock().unwrap() = None;

    #[component]
    fn OwnerHarness() -> impl IntoElement {
        let st = AppState::init();
        st.connect_lan("127.0.0.1".into(), 1, "1234".into(), None);
        let tab = st.sessions.get_untracked()[0].clone();
        let owner = tab.owner;
        assert!(owner.is_live(), "new session must have a live Owner");
        let st_close = st.clone();
        let tid = tab.id;
        view().flex_1().child(
            view()
                .role(AccessibilityRole::Button)
                .on_press(move |_: &PressEvent| {
                    st_close.close_session(tid);
                    let o = owner;
                    st_close.app_owner.run(|| {
                        spawn(async move {
                            // Wait two frames so the scheduled next-frame `owner.dispose()` runs.
                            next_frame().await;
                            next_frame().await;
                            *CLOSED_OK.lock().unwrap() = Some(!o.is_live());
                        });
                    });
                })
                .child(text("close-tab")),
        )
    }

    let mut cfg = EngineConfig::new(nsh_testing::windowed_root::<OwnerHarness>());
    cfg.environment.os = Os::Linux;
    let mut app = Headless::start(cfg).expect("headless starts");
    app.wait_for("close-tab").unwrap();
    app.press("close-tab").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        app.wait_for("close-tab").unwrap();
        if CLOSED_OK.lock().unwrap().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        *CLOSED_OK.lock().unwrap(),
        Some(true),
        "session Owner must be disposed after close_session"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn closing_full_terminal_resumes_active_tab_and_keeps_background_paused() {
    use nsh_core::element::Os;
    use nsh_engine::EngineConfig;
    use nsh_testing::Headless;

    let _guard = crate::tests::test_config_lock();
    let dir = crate::tests::reset_isolated_test_config_dir("term-unpause");

    #[component]
    fn TermPauseHarness() -> impl IntoElement {
        let st = AppState::init();
        st.connect_lan("127.0.0.1".into(), 1, "1234".into(), None);
        let tab = st.sessions.get_untracked()[0].clone();
        let tid = tab.id;

        // Enter Full terminal -> pauses stream.
        tab.set_terminal_mode(TerminalMode::Full);
        assert!(tab.stream_paused_sent.get());

        // Closing Full terminal must leave `stream_paused_sent == true` so the root
        // `sync_stream_paused` effect detects `true -> false` and actually resumes streaming.
        tab.set_terminal_mode(TerminalMode::Closed);
        assert!(tab.stream_paused_sent.get());

        // Background tab stays paused; active tab resumes (`stream_paused_sent` flips false).
        tab.sync_stream_paused(Some(tid + 999));
        assert!(tab.stream_paused_sent.get());
        tab.sync_stream_paused(Some(tid));
        assert!(!tab.stream_paused_sent.get());

        // Same contract for `Full -> Split`.
        tab.set_terminal_mode(TerminalMode::Full);
        assert!(tab.stream_paused_sent.get());
        tab.set_terminal_mode(TerminalMode::Split);
        assert!(tab.stream_paused_sent.get());
        tab.sync_stream_paused(Some(tid));
        assert!(!tab.stream_paused_sent.get());

        st.shutdown_all();
        view().child(text("term-unpause-ok"))
    }

    let mut cfg = EngineConfig::new(nsh_testing::windowed_root::<TermPauseHarness>());
    cfg.environment.os = Os::Linux;
    let mut app = Headless::start(cfg).expect("headless starts");
    app.wait_for("term-unpause-ok").unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn devices_req_gen_server_change_login_dismiss_and_lan_pin_error() {
    use nsh_core::element::Os;
    use nsh_engine::EngineConfig;
    use nsh_testing::Headless;
    use std::sync::{Mutex, mpsc};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let _guard = crate::tests::test_config_lock();
    let dir = crate::tests::reset_isolated_test_config_dir("m8-races");
    let cfg_path = dir.join("config.json");

    let rt = tokio::runtime::Runtime::new().unwrap();
    let listener = rt.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
    let addr = listener.local_addr().unwrap();

    let (req1_seen_tx, req1_seen_rx) = mpsc::channel::<()>();
    let (req1_release_tx, req1_release_rx) = tokio::sync::oneshot::channel::<()>();
    let (req2_sent_tx, req2_sent_rx) = mpsc::channel::<()>();

    let srv_handle = std::thread::spawn(move || {
        rt.block_on(async move {
            // Accept req1 and hold it until req2 completes first.
            let (mut s1, _) = listener.accept().await.expect("accepts req1");
            let mut buf = [0u8; 1024];
            let _ = s1.read(&mut buf).await;
            let _ = req1_seen_tx.send(());

            let (mut s2, _) = listener.accept().await.expect("accepts req2");
            let _ = s2.read(&mut buf).await;
            let body2 = r#"{"devices":[{"device_id":"d2","name":"NewPC","os":"linux","online":true,"lan_addrs":[],"direct_port":21121,"last_seen_ms":0}]}"#;
            let resp2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body2}",
                body2.len()
            );
            let _ = s2.write_all(resp2.as_bytes()).await;
            let _ = s2.flush().await;
            let _ = req2_sent_tx.send(());

            let _ = req1_release_rx.await;
            let body1 = r#"{"devices":[{"device_id":"d1","name":"OldPC","os":"linux","online":true,"lan_addrs":[],"direct_port":21121,"last_seen_ms":0}]}"#;
            let resp1 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body1}",
                body1.len()
            );
            let _ = s1.write_all(resp1.as_bytes()).await;
            let _ = s1.flush().await;
        });
    });

    let init_cfg = AppConfig {
        server_host: addr.to_string(),
        use_tls: false,
        auth_token: None,
        ..Default::default()
    };
    init_cfg.save(&cfg_path).unwrap();

    static CFG_SLOT: Mutex<Option<String>> = Mutex::new(None);
    static M8_OBS: Mutex<Option<Vec<String>>> = Mutex::new(None);
    *CFG_SLOT.lock().unwrap() = Some(cfg_path.display().to_string());
    *M8_OBS.lock().unwrap() = None;

    #[component]
    fn M8Harness() -> impl IntoElement {
        let st = AppState::init();
        let p = PathBuf::from(CFG_SLOT.lock().unwrap().clone().unwrap());
        st.config_path.set(p.clone());
        st.set_config(AppConfig::load_or_default(&p));
        st.sync_inputs_from_config(&st.get_config_untracked());

        // 1. `dismiss_login()` bumps `auth_gen` and resets `signing_in`.
        st.show_login.set(true);
        st.signing_in.set(true);
        let g0 = st.auth_gen.get();
        st.dismiss_login();
        assert!(!st.show_login.get_untracked());
        assert!(!st.signing_in.get_untracked());
        assert_eq!(st.auth_gen.get(), g0 + 1);

        let st_obs = st.clone();
        effect(move || {
            let names: Vec<String> = st_obs.devices.get().into_iter().map(|d| d.name).collect();
            *M8_OBS.lock().unwrap() = Some(names);
        });

        let st_r1 = st.clone();
        let st_r2 = st.clone();
        let st_srv = st.clone();
        let st_pin = st.clone();
        let bad_dir = p.parent().unwrap().to_path_buf();
        view()
            .flex_1()
            .child(
                view()
                    .role(AccessibilityRole::Button)
                    .on_press(move |_: &PressEvent| {
                        st_r1.update_config(|c| c.auth_token = Some("tok".into()));
                        st_r1.refresh_devices();
                    })
                    .child(text("fire-req1")),
            )
            .child(
                view()
                    .role(AccessibilityRole::Button)
                    .on_press(move |_: &PressEvent| {
                        st_r2.refresh_devices();
                    })
                    .child(text("fire-req2")),
            )
            .child(
                view()
                    .role(AccessibilityRole::Button)
                    .on_press(move |_: &PressEvent| {
                        // 3. Opening relay login while signed in preserves login on cancel; sign_out clears token & devices.
                        st_srv.open_relay_login();
                        assert!(st_srv.show_login.get_untracked());
                        assert!(st_srv.is_signed_in());
                        st_srv.dismiss_login();
                        assert!(!st_srv.show_login.get_untracked());
                        assert!(st_srv.is_signed_in());
                        st_srv.sign_out();
                        assert!(!st_srv.is_signed_in());
                        assert!(st_srv.devices.get_untracked().is_empty());
                        // 4. Failing `save_config()` makes `set_lan_pin()` return false.
                        st_pin.config_path.set(bad_dir.clone());
                        assert!(!st_pin.set_lan_pin("654321".into()));
                    })
                    .child(text("change-server-and-fail-pin")),
            )
            .child(text(move || {
                st.toast.get().unwrap_or_default()
            }))
            .child(text(move || {
                st.devices
                    .get()
                    .into_iter()
                    .map(|d| d.name)
                    .collect::<Vec<_>>()
                    .join(",")
            }))
    }

    let mut cfg = EngineConfig::new(nsh_testing::windowed_root::<M8Harness>());
    cfg.environment.os = Os::Linux;
    let mut app = Headless::start(cfg).expect("headless starts");
    app.wait_for("fire-req1").unwrap();

    // Out-of-order `devices_req_gen`: req2 finishes first (`NewPC`), then req1 (`OldPC`) arrives late.
    app.press("fire-req1").unwrap();
    req1_seen_rx.recv_timeout(Duration::from_secs(5)).expect("req1 reached server");
    app.press("fire-req2").unwrap();
    req2_sent_rx.recv_timeout(Duration::from_secs(5)).expect("req2 sent");
    app.wait_for("NewPC").expect("req2 populated NewPC");
    let _ = req1_release_tx.send(());
    let deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < deadline {
        app.wait_for("fire-req1").unwrap();
        if M8_OBS.lock().unwrap().as_ref().is_some_and(|v| v.iter().any(|n| n == "OldPC")) {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(
        M8_OBS.lock().unwrap().clone(),
        Some(vec!["NewPC".to_string()]),
        "older overlapping refresh_devices must not overwrite newer NewPC list"
    );

    app.press("change-server-and-fail-pin").unwrap();
    app.wait_for("fire-req1").unwrap();
    let _ = srv_handle.join();
    let _ = std::fs::remove_dir_all(&dir);
}
