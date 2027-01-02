use anyhow::Result;
use relaydesk_core::{
    capture::ScreenCapturer,
    codec::{BgraFrame, CodecPreference, EncoderConfig},
    host::{HostBackendFactory, HostConfig, HostEngine},
    input::InputInjector,
    transport::{TransportKind, api_client::RelayApiClient, ws_client::ServerEndpoint},
    viewer::{ConnectTarget, ViewerEvent, ViewerSession},
};
use relaydesk_proto::{
    ControlMsg, DisplayResolution, FileConflictPolicy, MouseButton, UnifiedKeyCode,
};
use relaydesk_server::{build_router, db::Db, state::ServerState};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;

struct SyntheticCapturer {
    w: u32,
    h: u32,
    tick: u32,
}

impl ScreenCapturer for SyntheticCapturer {
    fn dimensions(&self) -> (u32, u32) {
        (self.w, self.h)
    }

    fn capture_frame(&mut self) -> Result<Option<BgraFrame>> {
        self.tick = self.tick.wrapping_add(1);
        let stride = (self.w as usize) * 4;
        let mut data = vec![0u8; stride * (self.h as usize)];
        let bar = (self.tick * 12) % self.w;
        for y in 0..self.h {
            for x in 0..self.w {
                let idx = (y as usize) * stride + (x as usize) * 4;
                if x >= bar && x < bar + 40 {
                    data[idx] = 240; // B
                    data[idx + 1] = 200; // G
                    data[idx + 2] = 40; // R
                    data[idx + 3] = 255;
                } else {
                    data[idx] = 30;
                    data[idx + 1] = 60;
                    data[idx + 2] = 200;
                    data[idx + 3] = 255;
                }
            }
        }
        Ok(Some(BgraFrame {
            width: self.w,
            height: self.h,
            stride,
            data,
        }))
    }
}

#[derive(Default)]
struct RecordingInjector {
    events: Arc<Mutex<Vec<String>>>,
}

impl InputInjector for RecordingInjector {
    fn mouse_move(&mut self, x_norm: f32, y_norm: f32) -> Result<()> {
        self.events
            .lock()
            .unwrap()
            .push(format!("move:{x_norm:.2},{y_norm:.2}"));
        Ok(())
    }

    fn mouse_button(&mut self, button: MouseButton, down: bool) -> Result<()> {
        self.events
            .lock()
            .unwrap()
            .push(format!("btn:{button:?}:{down}"));
        Ok(())
    }

    fn mouse_wheel(&mut self, dx: f32, dy: f32) -> Result<()> {
        self.events
            .lock()
            .unwrap()
            .push(format!("wheel:{dx:.1},{dy:.1}"));
        Ok(())
    }

    fn key_event(&mut self, code: UnifiedKeyCode, down: bool) -> Result<()> {
        self.events
            .lock()
            .unwrap()
            .push(format!("key:{code:?}:{down}"));
        Ok(())
    }

    fn text_input(&mut self, text: &str) -> Result<()> {
        self.events.lock().unwrap().push(format!("text:{text}"));
        Ok(())
    }
}

struct MockFactory {
    recorded: Arc<Mutex<Vec<String>>>,
}

impl HostBackendFactory for MockFactory {
    fn create_session_io(&self) -> Result<(Box<dyn ScreenCapturer>, Box<dyn InputInjector>)> {
        Ok((
            Box::new(SyntheticCapturer {
                w: 640,
                h: 360,
                tick: 0,
            }),
            Box::new(RecordingInjector {
                events: Arc::clone(&self.recorded),
            }),
        ))
    }
}

#[tokio::test]
async fn e2e_pure_lan_direct_session_streams_h264_and_input() {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let factory = Arc::new(MockFactory {
        recorded: Arc::clone(&recorded),
    });

    let host = HostEngine::start(
        HostConfig {
            device_id: "lan-host".into(),
            device_name: "LAN Box".into(),
            server: None,
            auth_token: None,
            direct_port: 0,
            direct_token: Some("lan-pin-9999".into()),
            encoder_cfg: EncoderConfig {
                bitrate_bps: 1_500_000,
                max_fps: 30.0,
                skip_identical_frames: false,
                preference: Default::default(),
            },
            video_codec_preference: Default::default(),
            enable_lan_discovery: false,
            advertise_lan: false,
            privacy_blackout: false,
        },
        factory,
    )
    .await
    .unwrap();

    let (viewer_handle, mut events) = ViewerSession::connect_once(
        ConnectTarget::DirectLan {
            ip: "127.0.0.1".into(),
            port: host.direct_port(),
            direct_token: "lan-pin-9999".into(),
        },
        CodecPreference::Auto,
    )
    .await
    .unwrap();

    let mut saw_connected = false;
    let mut saw_frame = false;

    viewer_handle.send_control(ControlMsg::MouseMove {
        x_norm: 0.5,
        y_norm: 0.5,
    });
    viewer_handle.send_control(ControlMsg::KeyEvent {
        code: UnifiedKeyCode::Enter,
        down: true,
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(saw_connected && saw_frame) {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for viewer events")
            .expect("event channel closed early");
        match ev {
            ViewerEvent::Connected {
                transport,
                hostname,
                width,
                height,
                ..
            } => {
                assert_eq!(transport, TransportKind::LanDirect);
                assert_eq!(hostname, "LAN Box");
                assert_eq!((width, height), (640, 360));
                saw_connected = true;
            }
            ViewerEvent::Frame(f) => {
                assert_eq!((f.width, f.height), (640, 360));
                saw_frame = true;
            }
            _ => {}
        }
    }

    tokio::time::sleep(Duration::from_millis(100)).await;
    let got_inputs = recorded.lock().unwrap().clone();
    assert!(
        got_inputs.iter().any(|e| e == "key:Enter:true"),
        "expected Enter key event, got {got_inputs:?}"
    );

    viewer_handle.disconnect();
    host.stop();
}

#[tokio::test]
async fn e2e_relay_wss_session_streams_h264_and_input() {
    let db = Db::open_in_memory().unwrap();
    db.create_user("gewei", "Pass1234").unwrap();
    let secret = db.load_or_create_jwt_secret().unwrap();
    let state = Arc::new(ServerState::new(db, secret));
    let app = build_router(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let endpoint = ServerEndpoint {
        host: addr.to_string(),
        use_tls: false,
        ..Default::default()
    };
    let api = RelayApiClient::new(endpoint.clone()).unwrap();
    let login = api.login("gewei", "Pass1234").await.unwrap();

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let factory = Arc::new(MockFactory {
        recorded: Arc::clone(&recorded),
    });

    let host = HostEngine::start(
        HostConfig {
            device_id: "relay-host-1".into(),
            device_name: "Office Win10".into(),
            server: Some(endpoint),
            auth_token: Some(login.token.clone()),
            direct_port: 0,
            direct_token: None,
            encoder_cfg: EncoderConfig {
                bitrate_bps: 1_500_000,
                max_fps: 30.0,
                skip_identical_frames: false,
                preference: Default::default(),
            },
            video_codec_preference: Default::default(),
            enable_lan_discovery: false,
            advertise_lan: false,
            privacy_blackout: false,
        },
        factory,
    )
    .await
    .unwrap();

    // Wait for host agent registration
    for _ in 0..20 {
        let devs = api.list_devices(&login.token).await.unwrap();
        if devs.iter().any(|d| d.device_id == "relay-host-1") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let (viewer_handle, mut events) = ViewerSession::connect_once(
        ConnectTarget::Relay {
            endpoint: api.endpoint().clone(),
            auth_token: login.token.clone(),
            target_device_id: "relay-host-1".into(),
        },
        CodecPreference::Auto,
    )
    .await
    .unwrap();

    viewer_handle.send_control(ControlMsg::MouseButton {
        button: MouseButton::Left,
        down: true,
    });

    let mut saw_connected = false;
    let mut saw_frame = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(saw_connected && saw_frame) {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for relay viewer events")
            .expect("relay event channel closed");
        match ev {
            ViewerEvent::Connected {
                transport,
                hostname,
                width,
                height,
                ..
            } => {
                assert_eq!(transport, TransportKind::RelayWss);
                assert_eq!(hostname, "Office Win10");
                assert_eq!((width, height), (640, 360));
                saw_connected = true;
            }
            ViewerEvent::Frame(f) => {
                assert_eq!((f.width, f.height), (640, 360));
                saw_frame = true;
            }
            _ => {}
        }
    }

    tokio::time::sleep(Duration::from_millis(100)).await;
    let got_inputs = recorded.lock().unwrap().clone();
    assert!(
        got_inputs.iter().any(|e| e == "btn:Left:true"),
        "expected mouse click event, got {got_inputs:?}"
    );

    viewer_handle.disconnect();
    host.stop();
    server_task.abort();
}

#[tokio::test]
async fn e2e_file_browse_upload_download_and_displays() {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let factory = Arc::new(MockFactory {
        recorded: Arc::clone(&recorded),
    });

    let host = HostEngine::start(
        HostConfig {
            device_id: "ft-host".into(),
            device_name: "File Host".into(),
            server: None,
            auth_token: None,
            direct_port: 0,
            direct_token: Some("ft-pin".into()),
            encoder_cfg: EncoderConfig {
                bitrate_bps: 1_000_000,
                max_fps: 15.0,
                skip_identical_frames: true,
                preference: Default::default(),
            },
            video_codec_preference: Default::default(),
            enable_lan_discovery: false,
            advertise_lan: false,
            privacy_blackout: false,
        },
        factory,
    )
    .await
    .unwrap();

    let (viewer_handle, mut events) = ViewerSession::connect_once(
        ConnectTarget::DirectLan {
            ip: "127.0.0.1".into(),
            port: host.direct_port(),
            direct_token: "ft-pin".into(),
        },
        CodecPreference::Auto,
    )
    .await
    .unwrap();

    let root = std::env::temp_dir().join(format!("relaydesk-e2e-ft-{}", uuid::Uuid::new_v4()));
    let local_src = root.join("client_src");
    let remote_dir = root.join("remote_dir");
    let local_dl = root.join("client_dl");
    std::fs::create_dir_all(&local_src).unwrap();
    std::fs::create_dir_all(&remote_dir).unwrap();
    std::fs::create_dir_all(&local_dl).unwrap();

    let payload: Vec<u8> = (0..(150 * 1024)).map(|i| ((i * 7) % 256) as u8).collect();
    let src_file = local_src.join("design.bin");
    std::fs::write(&src_file, &payload).unwrap();

    // 1. Wait for DisplayList, then upload `design.bin` -> `remote_dir`.
    let mut saw_displays = false;
    let mut upload_done = false;
    let mut list_saw_uploaded = false;
    let mut download_done = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);

    while !(saw_displays && upload_done && list_saw_uploaded && download_done) {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for E2E file transfer")
            .expect("event channel closed");
        match ev {
            ViewerEvent::Displays { displays, .. } if !saw_displays => {
                assert_eq!(displays.len(), 1);
                saw_displays = true;
                viewer_handle.upload_path(
                    src_file.clone(),
                    remote_dir.to_string_lossy().to_string(),
                    FileConflictPolicy::Rename,
                );
            }
            ViewerEvent::TransferFinished {
                ok, is_upload: true, ..
            } if !upload_done => {
                assert!(ok, "upload should succeed");
                upload_done = true;
                viewer_handle.list_files(remote_dir.to_string_lossy().to_string());
            }
            ViewerEvent::FileList { entries, error, .. } if upload_done && !list_saw_uploaded => {
                assert!(error.is_none());
                let uploaded = entries
                    .iter()
                    .find(|e| e.name == "design.bin")
                    .expect("uploaded file should appear in remote listing");
                assert_eq!(uploaded.size, payload.len() as u64);
                list_saw_uploaded = true;
                viewer_handle.download_path(
                    uploaded.path.clone(),
                    local_dl.clone(),
                    FileConflictPolicy::Rename,
                );
            }
            ViewerEvent::TransferFinished {
                ok,
                is_upload: false,
                ..
            } if list_saw_uploaded => {
                assert!(ok, "download should succeed");
                download_done = true;
            }
            _ => {}
        }
    }

    assert_eq!(std::fs::read(remote_dir.join("design.bin")).unwrap(), payload);
    assert_eq!(std::fs::read(local_dl.join("design.bin")).unwrap(), payload);

    viewer_handle.disconnect();
    host.stop();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn e2e_managed_viewer_auto_reconnects_after_host_restart() {
    use relaydesk_core::codec::CodecPreference;
    use relaydesk_core::viewer::ConnectTarget;

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let factory = Arc::new(MockFactory {
        recorded: Arc::clone(&recorded),
    });

    let host1 = HostEngine::start(
        HostConfig {
            device_id: "rc-host".into(),
            device_name: "Reboot Box".into(),
            server: None,
            auth_token: None,
            direct_port: 0,
            direct_token: Some("rc-pin".into()),
            encoder_cfg: EncoderConfig {
                bitrate_bps: 1_500_000,
                max_fps: 20.0,
                skip_identical_frames: false,
                preference: Default::default(),
            },
            video_codec_preference: Default::default(),
            enable_lan_discovery: false,
            advertise_lan: false,
            privacy_blackout: false,
        },
        Arc::clone(&factory) as Arc<dyn HostBackendFactory>,
    )
    .await
    .unwrap();
    let port = host1.direct_port();

    let (handle, mut events) = ViewerSession::connect_managed(
        ConnectTarget::DirectLan {
            ip: "127.0.0.1".into(),
            port,
            direct_token: "rc-pin".into(),
        },
        CodecPreference::SoftwareOnly,
    );

    // 1. Confirm first connection succeeds.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for initial connect")
            .unwrap();
        if matches!(ev, ViewerEvent::Connected { .. }) {
            break;
        }
    }

    // 2. Stop host1 (simulating remote reboot) and wait for `Reconnecting`.
    host1.stop();
    drop(host1);
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let ev = tokio::time::timeout_at(deadline2, events.recv())
            .await
            .expect("timed out waiting for Reconnecting event")
            .unwrap();
        if matches!(ev, ViewerEvent::Reconnecting { .. }) {
            break;
        }
    }

    // 3. Start host2 on the same port and trigger `reconnect_now()` to verify instant recovery.
    let mut host2 = None;
    for _ in 0..20 {
        match HostEngine::start(
            HostConfig {
                device_id: "rc-host".into(),
                device_name: "Reboot Box 2".into(),
                server: None,
                auth_token: None,
                direct_port: port,
                direct_token: Some("rc-pin".into()),
                encoder_cfg: EncoderConfig {
                    bitrate_bps: 1_500_000,
                    max_fps: 20.0,
                    skip_identical_frames: false,
                    preference: Default::default(),
                },
                video_codec_preference: Default::default(),
                enable_lan_discovery: false,
                advertise_lan: false,
                privacy_blackout: false,
            },
            Arc::clone(&factory) as Arc<dyn HostBackendFactory>,
        )
        .await
        {
            Ok(h) => {
                host2 = Some(h);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    let host2 = host2.expect("host2 should rebind port after host1 stop");
    handle.reconnect_now();

    let mut reconnected = false;
    let mut got_new_frame = false;
    let deadline3 = tokio::time::Instant::now() + Duration::from_secs(6);
    while !(reconnected && got_new_frame) {
        let ev = tokio::time::timeout_at(deadline3, events.recv())
            .await
            .expect("timed out waiting for auto-reconnect recovery")
            .unwrap();
        match ev {
            ViewerEvent::Connected { hostname, .. } if hostname == "Reboot Box 2" => {
                reconnected = true;
            }
            ViewerEvent::Frame(_) if reconnected => {
                got_new_frame = true;
            }
            _ => {}
        }
    }

    handle.disconnect();
    host2.stop();
}

struct ResizableCapturer {
    w: u32,
    h: u32,
    tick: u32,
    modes: Vec<DisplayResolution>,
}

impl ScreenCapturer for ResizableCapturer {
    fn dimensions(&self) -> (u32, u32) {
        (self.w, self.h)
    }

    fn is_headless(&self) -> bool {
        true
    }

    fn available_resolutions(&self) -> Vec<DisplayResolution> {
        self.modes.clone()
    }

    fn set_resolution(&mut self, width: u32, height: u32) -> Result<()> {
        if self.modes.iter().any(|m| m.width == width && m.height == height) {
            self.w = width;
            self.h = height;
            Ok(())
        } else {
            anyhow::bail!("unsupported mode {width}x{height}")
        }
    }

    fn capture_frame(&mut self) -> Result<Option<BgraFrame>> {
        self.tick = self.tick.wrapping_add(1);
        let stride = (self.w as usize) * 4;
        let mut data = vec![0u8; stride * (self.h as usize)];
        let bar = (self.tick * 16) % self.w.max(1);
        for y in 0..self.h {
            for x in 0..self.w {
                let idx = (y as usize) * stride + (x as usize) * 4;
                if x >= bar && x < bar + 32 {
                    data[idx] = 220;
                    data[idx + 1] = 240;
                    data[idx + 2] = 60;
                    data[idx + 3] = 255;
                } else {
                    data[idx] = 40;
                    data[idx + 1] = 120;
                    data[idx + 2] = 180;
                    data[idx + 3] = 255;
                }
            }
        }
        Ok(Some(BgraFrame {
            width: self.w,
            height: self.h,
            stride,
            data,
        }))
    }
}

struct ResizableFactory;

impl HostBackendFactory for ResizableFactory {
    fn create_session_io(&self) -> Result<(Box<dyn ScreenCapturer>, Box<dyn InputInjector>)> {
        Ok((
            Box::new(ResizableCapturer {
                w: 800,
                h: 600,
                tick: 0,
                modes: vec![
                    DisplayResolution { width: 1280, height: 720 },
                    DisplayResolution { width: 800, height: 600 },
                ],
            }),
            Box::new(RecordingInjector::default()),
        ))
    }
}

#[tokio::test]
async fn e2e_headless_resolution_query_and_dynamic_switch() {
    let host = HostEngine::start(
        HostConfig {
            device_id: "res-host".into(),
            device_name: "Headless Box".into(),
            server: None,
            auth_token: None,
            direct_port: 0,
            direct_token: Some("res-pin".into()),
            encoder_cfg: EncoderConfig {
                bitrate_bps: 1_500_000,
                max_fps: 30.0,
                skip_identical_frames: false,
                preference: relaydesk_core::codec::CodecPreference::SoftwareOnly,
            },
            video_codec_preference: Default::default(),
            enable_lan_discovery: false,
            advertise_lan: false,
            privacy_blackout: false,
        },
        Arc::new(ResizableFactory),
    )
    .await
    .unwrap();

    let (handle, mut events) = ViewerSession::connect_once(
        ConnectTarget::DirectLan {
            ip: "127.0.0.1".into(),
            port: host.direct_port(),
            direct_token: "res-pin".into(),
        },
        CodecPreference::SoftwareOnly,
    )
    .await
    .unwrap();

    let mut saw_modes = false;
    let mut switched_ok = false;
    let mut saw_720p_frame = false;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while !(saw_modes && switched_ok && saw_720p_frame) {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for resolution switch events")
            .expect("event channel closed early");
        match ev {
            ViewerEvent::Displays {
                displays,
                active_index,
                modes,
                is_headless,
            } if !saw_modes => {
                assert!(is_headless);
                assert_eq!(active_index, 0);
                assert_eq!((displays[0].width, displays[0].height), (800, 600));
                assert_eq!(modes.len(), 2);
                saw_modes = true;
                handle.set_resolution(1280, 720);
            }
            ViewerEvent::ResolutionChanged {
                ok, width, height, ..
            } => {
                assert!(ok);
                assert_eq!((width, height), (1280, 720));
                switched_ok = true;
            }
            ViewerEvent::Frame(f) if switched_ok && (f.width, f.height) == (1280, 720) => {
                saw_720p_frame = true;
            }
            _ => {}
        }
    }

    handle.disconnect();
    host.stop();
}

#[tokio::test]
async fn e2e_native_terminal_and_tcp_tunnel_over_session() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Start a mock remote TCP service on the host side.
    let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_port = echo_listener.local_addr().unwrap().port();
    let echo_task = tokio::spawn(async move {
        let (mut sock, _) = echo_listener.accept().await.unwrap();
        let mut buf = [0u8; 256];
        let n = sock.read(&mut buf).await.unwrap();
        sock.write_all(&buf[..n]).await.unwrap();
    });

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let factory = Arc::new(MockFactory {
        recorded: Arc::clone(&recorded),
    });

    let host = HostEngine::start(
        HostConfig {
            device_id: "term-tun-host".into(),
            device_name: "Dev Box".into(),
            server: None,
            auth_token: None,
            direct_port: 0,
            direct_token: Some("tt-pin".into()),
            encoder_cfg: EncoderConfig {
                bitrate_bps: 1_500_000,
                max_fps: 20.0,
                skip_identical_frames: false,
                preference: relaydesk_core::codec::CodecPreference::SoftwareOnly,
            },
            video_codec_preference: Default::default(),
            enable_lan_discovery: false,
            advertise_lan: false,
            privacy_blackout: false,
        },
        factory,
    )
    .await
    .unwrap();

    let (handle, mut events) = ViewerSession::connect_once(
        ConnectTarget::DirectLan {
            ip: "127.0.0.1".into(),
            port: host.direct_port(),
            direct_token: "tt-pin".into(),
        },
        CodecPreference::SoftwareOnly,
    )
    .await
    .unwrap();

    // Wait for Connected, then open native PTY terminal AND add a TCP tunnel rule.
    let timeout_secs = if cfg!(target_os = "windows") { 45 } else { 8 };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for connect")
            .unwrap();
        if matches!(ev, ViewerEvent::Connected { .. }) {
            break;
        }
    }

    let nl = if cfg!(target_os = "windows") { "\r\n" } else { "\n" };
    handle.open_terminal(1, 80, 24);
    handle.terminal_resize(1, 100, 28);
    handle.terminal_input(1, format!("echo E2E_TERM_WORKS_中文{nl}").into_bytes());
    handle.add_tunnel(0, "127.0.0.1".into(), echo_port);

    let mut term_buf = Vec::new();
    let mut term_sent_exit = false;
    let mut term_exit_code: Option<Option<i32>> = None;
    let mut local_tunnel_port: Option<u16> = None;
    let mut tunnel_verified = false;

    while !(term_exit_code.is_some() && tunnel_verified) {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for terminal & tunnel E2E")
            .expect("event channel closed");
        match ev {
            ViewerEvent::TerminalOutput { id: 1, data } => {
                term_buf.extend_from_slice(&data);
                if !term_sent_exit
                    && String::from_utf8_lossy(&term_buf).contains("E2E_TERM_WORKS_中文")
                {
                    term_sent_exit = true;
                    handle.terminal_input(1, format!("exit 7{nl}").into_bytes());
                }
            }
            ViewerEvent::TerminalClosed {
                id: 1, exit_code, ..
            } => term_exit_code = Some(exit_code),
            ViewerEvent::TunnelsUpdated(rules) if local_tunnel_port.is_none() && !rules.is_empty() => {
                let lp = rules[0].local_port;
                local_tunnel_port = Some(lp);
                // Connect through the forwarded local port to the remote echo server.
                let mut client = tokio::net::TcpStream::connect(("127.0.0.1", lp))
                    .await
                    .unwrap();
                client.write_all(b"e2e-tunnel-ping").await.unwrap();
                let mut resp = [0u8; 64];
                let n = client.read(&mut resp).await.unwrap();
                assert_eq!(&resp[..n], b"e2e-tunnel-ping");
                tunnel_verified = true;
            }
            _ => {}
        }
    }

    let term_out = String::from_utf8_lossy(&term_buf);
    assert!(
        term_out.contains("E2E_TERM_WORKS_中文"),
        "expected terminal marker in output, got: {term_out:?}"
    );
    assert_eq!(term_exit_code, Some(Some(7)));

    // Reopen a second terminal session on the same connection after the first exited.
    handle.open_terminal(2, 90, 20);
    handle.terminal_input(2, format!("echo E2E_TERM_REOPEN_OK{nl}").into_bytes());
    let mut term2_buf = Vec::new();
    let mut term2_sent_exit = false;
    let mut term2_done = false;
    while !term2_done {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for reopened terminal E2E")
            .expect("event channel closed");
        match ev {
            ViewerEvent::TerminalOutput { id: 2, data } => {
                term2_buf.extend_from_slice(&data);
                if !term2_sent_exit
                    && String::from_utf8_lossy(&term2_buf).contains("E2E_TERM_REOPEN_OK")
                {
                    term2_sent_exit = true;
                    handle.terminal_input(2, format!("exit 0{nl}").into_bytes());
                }
            }
            ViewerEvent::TerminalClosed {
                id: 2,
                exit_code: Some(0),
                ..
            } => term2_done = true,
            _ => {}
        }
    }
    assert!(
        String::from_utf8_lossy(&term2_buf).contains("E2E_TERM_REOPEN_OK"),
        "expected reopen marker in second terminal output"
    );

    handle.disconnect();
    host.stop();
    echo_task.abort();
}

struct ShortcutRecordingInjector {
    combos: Arc<Mutex<Vec<Vec<UnifiedKeyCode>>>>,
    fail_cad: bool,
}

impl InputInjector for ShortcutRecordingInjector {
    fn mouse_move(&mut self, _x_norm: f32, _y_norm: f32) -> Result<()> {
        Ok(())
    }
    fn mouse_button(&mut self, _button: MouseButton, _down: bool) -> Result<()> {
        Ok(())
    }
    fn mouse_wheel(&mut self, _dx: f32, _dy: f32) -> Result<()> {
        Ok(())
    }
    fn key_event(&mut self, _code: UnifiedKeyCode, _down: bool) -> Result<()> {
        Ok(())
    }
    fn text_input(&mut self, _text: &str) -> Result<()> {
        Ok(())
    }
    fn send_key_combo(&mut self, keys: &[UnifiedKeyCode]) -> Result<()> {
        self.combos.lock().unwrap().push(keys.to_vec());
        Ok(())
    }
    fn send_ctrl_alt_del(&mut self) -> Result<()> {
        if self.fail_cad {
            anyhow::bail!("Ctrl+Alt+Del requires RelayDesk Windows Service");
        }
        Ok(())
    }
}

struct ShortcutMockFactory {
    combos: Arc<Mutex<Vec<Vec<UnifiedKeyCode>>>>,
    fail_cad: bool,
}

impl HostBackendFactory for ShortcutMockFactory {
    fn create_session_io(&self) -> Result<(Box<dyn ScreenCapturer>, Box<dyn InputInjector>)> {
        Ok((
            Box::new(SyntheticCapturer {
                w: 640,
                h: 360,
                tick: 0,
            }),
            Box::new(ShortcutRecordingInjector {
                combos: Arc::clone(&self.combos),
                fail_cad: self.fail_cad,
            }),
        ))
    }
}

#[tokio::test]
async fn e2e_send_key_combo_and_host_notice_propagation() {
    let combos = Arc::new(Mutex::new(Vec::new()));
    let factory = Arc::new(ShortcutMockFactory {
        combos: Arc::clone(&combos),
        fail_cad: true,
    });

    let host = HostEngine::start(
        HostConfig {
            device_id: "sc-host".into(),
            device_name: "Shortcut Host".into(),
            server: None,
            auth_token: None,
            direct_port: 0,
            direct_token: Some("sc-pin".into()),
            encoder_cfg: EncoderConfig {
                bitrate_bps: 1_500_000,
                max_fps: 20.0,
                skip_identical_frames: false,
                preference: relaydesk_core::codec::CodecPreference::SoftwareOnly,
            },
            video_codec_preference: Default::default(),
            enable_lan_discovery: false,
            advertise_lan: false,
            privacy_blackout: false,
        },
        factory,
    )
    .await
    .unwrap();

    let (handle, mut events) = ViewerSession::connect_once(
        ConnectTarget::DirectLan {
            ip: "127.0.0.1".into(),
            port: host.direct_port(),
            direct_token: "sc-pin".into(),
        },
        CodecPreference::SoftwareOnly,
    )
    .await
    .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for connect")
            .unwrap();
        if matches!(ev, ViewerEvent::Connected { .. }) {
            break;
        }
    }

    handle.send_key_combo(vec![UnifiedKeyCode::MetaLeft, UnifiedKeyCode::KeyL]);
    handle.send_key_combo(vec![UnifiedKeyCode::AltLeft, UnifiedKeyCode::Tab]);
    handle.send_key_combo(vec![
        UnifiedKeyCode::ControlLeft,
        UnifiedKeyCode::ShiftLeft,
        UnifiedKeyCode::Escape,
    ]);
    handle.send_control(ControlMsg::SendCtrlAltDel);

    let mut notice = None;
    while notice.is_none() {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for HostNotice on failed Ctrl+Alt+Del")
            .expect("event channel closed");
        if let ViewerEvent::Notice(msg) = ev {
            notice = Some(msg);
        }
    }

    let got_notice = notice.unwrap();
    assert!(
        got_notice.contains("Windows Service"),
        "expected service hint notice, got: {got_notice:?}"
    );

    let got_combos = combos.lock().unwrap().clone();
    assert_eq!(
        got_combos,
        vec![
            vec![UnifiedKeyCode::MetaLeft, UnifiedKeyCode::KeyL],
            vec![UnifiedKeyCode::AltLeft, UnifiedKeyCode::Tab],
            vec![
                UnifiedKeyCode::ControlLeft,
                UnifiedKeyCode::ShiftLeft,
                UnifiedKeyCode::Escape,
            ],
        ]
    );

    handle.disconnect();
    host.stop();
}

#[tokio::test]
async fn e2e_tls_sni_override_with_cert_pinning_and_skip_verify() {
    let db = Db::open_in_memory().unwrap();
    db.create_user("gewei", "Pass1234").unwrap();
    let tls_mat = relaydesk_server::tls::load_or_create_self_signed(&db).unwrap();
    let secret = db.load_or_create_jwt_secret().unwrap();
    let state = Arc::new(ServerState::new(db, secret));
    let app = build_router(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        relaydesk_server::tls::serve_tls(
            listener,
            tls_mat.acceptor,
            app,
            std::future::pending::<()>(),
        )
        .await
        .unwrap();
    });

    // 1. Default strict verification (without SNI override) MUST reject self-signed server.
    let strict_ep = ServerEndpoint {
        host: addr.to_string(),
        use_tls: true,
        ..Default::default()
    };
    let strict_api = RelayApiClient::new(strict_ep).unwrap();
    assert!(
        strict_api.login("gewei", "Pass1234").await.is_err(),
        "strict TLS verification must reject untrusted self-signed cert"
    );

    // 2. Wrong SHA-256 certificate pin MUST be rejected (MITM protection).
    let wrong_pin_ep = ServerEndpoint {
        host: addr.to_string(),
        use_tls: true,
        tls_sni_override: Some("www.microsoft.com".into()),
        tls_cert_sha256: Some("0".repeat(64)),
        ..Default::default()
    };
    let wrong_pin_api = RelayApiClient::new(wrong_pin_ep).unwrap();
    assert!(
        wrong_pin_api.login("gewei", "Pass1234").await.is_err(),
        "mismatched SHA-256 pin must be rejected"
    );

    // 3. Exact SHA-256 certificate pin + SNI override ("www.microsoft.com") succeeds for
    //    BOTH REST API and full WSS dual-channel H.264 video + control relay!
    let pinned_ep = ServerEndpoint {
        host: addr.to_string(),
        use_tls: true,
        tls_sni_override: Some("www.microsoft.com".into()),
        tls_cert_sha256: Some(tls_mat.sha256_colon.clone()),
        ..Default::default()
    };
    let pinned_api = RelayApiClient::new(pinned_ep.clone()).unwrap();
    let login = pinned_api.login("gewei", "Pass1234").await.unwrap();

    let recorded = Arc::new(Mutex::new(Vec::new()));
    let factory = Arc::new(MockFactory {
        recorded: Arc::clone(&recorded),
    });
    let host = HostEngine::start(
        HostConfig {
            device_id: "sni-host-1".into(),
            device_name: "SNI Win10".into(),
            server: Some(pinned_ep.clone()),
            auth_token: Some(login.token.clone()),
            direct_port: 0,
            direct_token: None,
            encoder_cfg: EncoderConfig {
                bitrate_bps: 1_500_000,
                max_fps: 30.0,
                skip_identical_frames: false,
                preference: Default::default(),
            },
            video_codec_preference: Default::default(),
            enable_lan_discovery: false,
            advertise_lan: false,
            privacy_blackout: false,
        },
        factory,
    )
    .await
    .unwrap();

    // Wait for host agent to register over WSS with SNI override + cert pinning.
    let mut found = false;
    for _ in 0..30 {
        let devs = pinned_api.list_devices(&login.token).await.unwrap();
        if devs.iter().any(|d| d.device_id == "sni-host-1") {
            found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(found, "host agent did not register over TLS SNI-override WSS");

    let (handle, mut events) = ViewerSession::connect_once(
        ConnectTarget::Relay {
            endpoint: pinned_api.endpoint().clone(),
            auth_token: login.token.clone(),
            target_device_id: "sni-host-1".into(),
        },
        CodecPreference::Auto,
    )
    .await
    .unwrap();

    let mut got_frame = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(ViewerEvent::Frame(f))) =
            tokio::time::timeout_at(deadline, events.recv()).await
        {
            assert_eq!((f.width, f.height), (640, 360));
            got_frame = true;
            break;
        }
    }
    assert!(got_frame, "did not receive H.264 video frame over TLS SNI-override WSS");

    // 4. wstunnel-style SNI override alone (without pin or explicit skip flag) succeeds automatically.
    let sni_auto_ep = ServerEndpoint {
        host: addr.to_string(),
        use_tls: true,
        tls_sni_override: Some("www.microsoft.com".into()),
        ..Default::default()
    };
    let sni_auto_api = RelayApiClient::new(sni_auto_ep).unwrap();
    let login2 = sni_auto_api.login("gewei", "Pass1234").await.unwrap();
    assert_eq!(login2.username, "gewei");

    // 5. Explicit skip-verify mode without SNI override also succeeds.
    let insecure_ep = ServerEndpoint {
        host: addr.to_string(),
        use_tls: true,
        tls_insecure_skip_verify: true,
        ..Default::default()
    };
    let insecure_api = RelayApiClient::new(insecure_ep).unwrap();
    let login3 = insecure_api.login("gewei", "Pass1234").await.unwrap();
    assert_eq!(login3.username, "gewei");

    handle.disconnect();
    host.stop();
    server_task.abort();
}

#[tokio::test]
async fn e2e_live_config_hot_reload_preserves_active_session_and_rotates_pin() {
    let factory = Arc::new(MockFactory {
        recorded: Arc::new(Mutex::new(Vec::new())),
    });
    let mut cfg = HostConfig {
        device_id: "live-reload-host".into(),
        device_name: "OldName".into(),
        server: None,
        auth_token: None,
        direct_port: 0,
        direct_token: Some("old-pin-1111".into()),
        encoder_cfg: EncoderConfig {
            bitrate_bps: 1_500_000,
            max_fps: 30.0,
            skip_identical_frames: false,
            preference: CodecPreference::SoftwareOnly,
        },
        video_codec_preference: Default::default(),
        enable_lan_discovery: false,
        advertise_lan: false,
        privacy_blackout: false,
    };

    let mut host = HostEngine::start(cfg.clone(), factory).await.unwrap();
    let port = host.direct_port();

    // 1. Connect viewer 1 with the original PIN.
    let (v1, mut ev1) = ViewerSession::connect_once(
        ConnectTarget::DirectLan {
            ip: "127.0.0.1".into(),
            port,
            direct_token: "old-pin-1111".into(),
        },
        CodecPreference::SoftwareOnly,
    )
    .await
    .unwrap();

    let mut v1_saw_frame = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(ViewerEvent::Frame(_))) = tokio::time::timeout_at(deadline, ev1.recv()).await
        {
            v1_saw_frame = true;
            break;
        }
    }
    assert!(v1_saw_frame, "viewer 1 should receive initial frame");

    // 2. Rotate LAN PIN & device name live — must succeed without dropping viewer 1.
    cfg.direct_token = Some("new-pin-2222".into());
    cfg.device_name = "NewName".into();
    assert!(
        host.try_update_live_config(&cfg).await,
        "PIN + LAN device_name change should hot-update without restart"
    );

    // 3. Old PIN is now rejected, while new PIN connects cleanly.
    let old_pin_res = ViewerSession::connect_once(
        ConnectTarget::DirectLan {
            ip: "127.0.0.1".into(),
            port,
            direct_token: "old-pin-1111".into(),
        },
        CodecPreference::SoftwareOnly,
    )
    .await;
    assert!(old_pin_res.is_err(), "old PIN must be rejected after rotation");

    let (v2, mut ev2) = ViewerSession::connect_once(
        ConnectTarget::DirectLan {
            ip: "127.0.0.1".into(),
            port,
            direct_token: "new-pin-2222".into(),
        },
        CodecPreference::SoftwareOnly,
    )
    .await
    .unwrap();

    // Verify viewer 2 gets the updated hostname and viewer 1 is still streaming frames (never disconnected).
    let mut v2_hostname = None;
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline2 {
        if let Ok(Some(ViewerEvent::Connected { hostname, .. })) =
            tokio::time::timeout_at(deadline2, ev2.recv()).await
        {
            v2_hostname = Some(hostname);
            break;
        }
    }
    assert_eq!(v2_hostname.as_deref(), Some("NewName"));

    let mut v1_still_alive = false;
    let deadline3 = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline3 {
        match tokio::time::timeout_at(deadline3, ev1.recv()).await {
            Ok(Some(ViewerEvent::Frame(_))) => {
                v1_still_alive = true;
                break;
            }
            Ok(Some(ViewerEvent::Disconnected(reason))) => {
                panic!("viewer 1 was disconnected during live hot-reload: {reason}");
            }
            _ => {}
        }
    }
    assert!(v1_still_alive, "viewer 1 should continue receiving frames");

    // 4. Changing direct_port must signal restart required (`false`).
    let mut port_cfg = cfg.clone();
    port_cfg.direct_port = port.wrapping_add(1);
    assert!(
        !host.try_update_live_config(&port_cfg).await,
        "direct_port change must require full restart"
    );

    v1.disconnect();
    v2.disconnect();
    host.stop_and_wait().await;
}

#[tokio::test]
async fn e2e_session_hello_protocol_mismatch_disconnects_cleanly() {
    use relaydesk_core::transport::{DualSessionTransport, FrameChannel};
    use relaydesk_proto::{PROTOCOL_VERSION, WireFrame};
    use tokio::net::TcpStream;

    // 1. Viewer disconnects cleanly with a clear error (and never emits Connected) when host
    //    announces a mismatched SessionHello.protocol_version.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let (c_vid, s_vid) = tokio::join!(TcpStream::connect(addr), listener.accept());
    let (c_ctrl, s_ctrl) = tokio::join!(TcpStream::connect(addr), listener.accept());

    let viewer_transport = DualSessionTransport {
        kind: TransportKind::RelayWss,
        mode: relaydesk_proto::SessionMode::Desktop,
        video: Some(FrameChannel::from_tcp(c_vid.unwrap())),
        ctrl: FrameChannel::from_tcp(c_ctrl.unwrap()),
    };
    let mut mock_host_ctrl = FrameChannel::from_tcp(s_ctrl.unwrap().0);
    let _mock_host_vid = s_vid.unwrap().0;

    let (handle, mut events) =
        ViewerSession::start_with_transport_and_codec(viewer_transport, CodecPreference::SoftwareOnly);

    // Viewer must announce its own SessionHello with PROTOCOL_VERSION first.
    let first = tokio::time::timeout(Duration::from_secs(3), mock_host_ctrl.rx.recv())
        .await
        .expect("timed out waiting for viewer SessionHello")
        .unwrap()
        .unwrap();
    assert!(matches!(
        first,
        WireFrame::Control(ControlMsg::SessionHello {
            protocol_version,
            ..
        }) if protocol_version == PROTOCOL_VERSION
    ));

    // Mock host replies with outdated protocol_version (v1 vs v2).
    mock_host_ctrl
        .tx
        .send(&WireFrame::Control(ControlMsg::SessionHello {
            protocol_version: PROTOCOL_VERSION.saturating_sub(1),
            width: 1920,
            height: 1080,
            hostname: "old-host".into(),
            os: "linux".into(),
            supported_codecs: Vec::new(),
        }))
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut disconnect_reason = None;
    while disconnect_reason.is_none() {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for viewer disconnect on protocol mismatch")
            .expect("event channel closed");
        match ev {
            ViewerEvent::Connected { .. } => {
                panic!("viewer must not emit Connected on protocol version mismatch");
            }
            ViewerEvent::Disconnected(reason) => {
                disconnect_reason = Some(reason);
            }
            _ => {}
        }
    }
    let reason = disconnect_reason.unwrap();
    assert!(
        reason.contains("protocol version mismatch"),
        "expected clear protocol mismatch reason, got: {reason:?}"
    );
    handle.disconnect();

    // 2. Host rejects a mismatched SessionHello over WSS relay cleanly (without starting session).
    let db = Db::open_in_memory().unwrap();
    db.create_user("gewei", "Pass1234").unwrap();
    let secret = db.load_or_create_jwt_secret().unwrap();
    let state = Arc::new(ServerState::new(db, secret));
    let app = build_router(state);

    let relay_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay_addr = relay_listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        axum::serve(relay_listener, app).await.unwrap();
    });

    let endpoint = ServerEndpoint {
        host: relay_addr.to_string(),
        use_tls: false,
        ..Default::default()
    };
    let api = RelayApiClient::new(endpoint.clone()).unwrap();
    let login = api.login("gewei", "Pass1234").await.unwrap();

    let host = HostEngine::start(
        HostConfig {
            device_id: "ver-host".into(),
            device_name: "Versioned Host".into(),
            server: Some(endpoint.clone()),
            auth_token: Some(login.token.clone()),
            direct_port: 0,
            direct_token: None,
            encoder_cfg: EncoderConfig {
                bitrate_bps: 1_000_000,
                max_fps: 15.0,
                skip_identical_frames: true,
                preference: CodecPreference::SoftwareOnly,
            },
            video_codec_preference: Default::default(),
            enable_lan_discovery: false,
            advertise_lan: false,
            privacy_blackout: false,
        },
        Arc::new(MockFactory {
            recorded: Arc::new(Mutex::new(Vec::new())),
        }),
    )
    .await
    .unwrap();

    for _ in 0..20 {
        let devs = api.list_devices(&login.token).await.unwrap();
        if devs.iter().any(|d| d.device_id == "ver-host") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let session = api.create_session(&login.token, "ver-host").await.unwrap();
    let mut viewer_relay = relaydesk_core::transport::ws_client::connect_relay_session(
        &endpoint,
        &session.session_id,
        &session.session_token,
        "viewer",
    )
    .await
    .unwrap();

    // Send mismatched SessionHello v1 from viewer over relay.
    viewer_relay
        .ctrl
        .tx
        .send(&WireFrame::Control(ControlMsg::SessionHello {
            protocol_version: PROTOCOL_VERSION.saturating_sub(1),
            width: 0,
            height: 0,
            hostname: String::new(),
            os: "linux".into(),
            supported_codecs: Vec::new(),
        }))
        .await
        .unwrap();

    // Host should reply with its SessionHello + HostNotice and close the relay control channel.
    let mut saw_notice = false;
    let mut saw_close = false;
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_close {
        match tokio::time::timeout_at(deadline2, viewer_relay.ctrl.rx.recv()).await {
            Ok(Ok(Some(WireFrame::Control(ControlMsg::HostNotice { message })))) => {
                assert!(message.contains("protocol version mismatch"));
                saw_notice = true;
            }
            Ok(Ok(Some(WireFrame::Control(ControlMsg::SessionHello {
                protocol_version,
                ..
            })))) => {
                assert_eq!(protocol_version, PROTOCOL_VERSION);
            }
            Ok(Ok(None)) | Ok(Err(_)) => {
                saw_close = true;
            }
            Ok(Ok(Some(other))) => {
                panic!("host must not stream session frames after mismatch, got {other:?}");
            }
            Err(_) => panic!("timed out waiting for host to close mismatched relay session"),
        }
    }
    assert!(saw_notice, "host should send HostNotice explaining mismatch");

    host.stop_and_wait().await;
    server_task.abort();
}

#[tokio::test]
async fn e2e_download_path_honors_conflict_policy_overwrite_skip_rename() {
    let host = HostEngine::start(
        HostConfig {
            device_id: "dl-conflict-host".into(),
            device_name: "Conflict Host".into(),
            server: None,
            auth_token: None,
            direct_port: 0,
            direct_token: Some("cf-pin".into()),
            encoder_cfg: EncoderConfig {
                bitrate_bps: 1_000_000,
                max_fps: 15.0,
                skip_identical_frames: true,
                preference: CodecPreference::SoftwareOnly,
            },
            video_codec_preference: Default::default(),
            enable_lan_discovery: false,
            advertise_lan: false,
            privacy_blackout: false,
        },
        Arc::new(MockFactory {
            recorded: Arc::new(Mutex::new(Vec::new())),
        }),
    )
    .await
    .unwrap();

    let (handle, mut events) = ViewerSession::connect_once(
        ConnectTarget::DirectLan {
            ip: "127.0.0.1".into(),
            port: host.direct_port(),
            direct_token: "cf-pin".into(),
        },
        CodecPreference::SoftwareOnly,
    )
    .await
    .unwrap();

    let root = std::env::temp_dir().join(format!("relaydesk-e2e-dlpol-{}", uuid::Uuid::new_v4()));
    let remote_dir = root.join("remote");
    let local_dir = root.join("local");
    std::fs::create_dir_all(&remote_dir).unwrap();
    std::fs::create_dir_all(&local_dir).unwrap();

    let remote_file = remote_dir.join("doc.txt");
    let local_file = local_dir.join("doc.txt");
    std::fs::write(&remote_file, b"HOST-NEW").unwrap();
    std::fs::write(&local_file, b"VIEWER-OLD").unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for Connected")
            .unwrap();
        if matches!(ev, ViewerEvent::Connected { .. }) {
            break;
        }
    }

    async fn wait_dl_finish(events: &mut tokio::sync::mpsc::Receiver<ViewerEvent>) {
        let dl_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let ev = tokio::time::timeout_at(dl_deadline, events.recv())
                .await
                .expect("timed out waiting for TransferFinished")
                .unwrap();
            if let ViewerEvent::TransferFinished {
                ok,
                is_upload: false,
                ..
            } = ev
            {
                assert!(ok, "download should finish cleanly");
                break;
            }
        }
    }

    // 1. Skip preserves existing file.
    handle.download_path(
        remote_file.to_string_lossy().to_string(),
        local_dir.clone(),
        FileConflictPolicy::Skip,
    );
    wait_dl_finish(&mut events).await;
    assert_eq!(std::fs::read(&local_file).unwrap(), b"VIEWER-OLD");
    assert!(!local_dir.join("doc (1).txt").exists());

    // 2. Rename keeps existing file and writes `doc (1).txt`.
    handle.download_path(
        remote_file.to_string_lossy().to_string(),
        local_dir.clone(),
        FileConflictPolicy::Rename,
    );
    wait_dl_finish(&mut events).await;
    assert_eq!(std::fs::read(&local_file).unwrap(), b"VIEWER-OLD");
    assert_eq!(
        std::fs::read(local_dir.join("doc (1).txt")).unwrap(),
        b"HOST-NEW"
    );

    // 3. Overwrite replaces existing file in place.
    handle.download_path(
        remote_file.to_string_lossy().to_string(),
        local_dir.clone(),
        FileConflictPolicy::Overwrite,
    );
    wait_dl_finish(&mut events).await;
    assert_eq!(std::fs::read(&local_file).unwrap(), b"HOST-NEW");

    handle.disconnect();
    host.stop_and_wait().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn e2e_control_only_file_transfer_and_terminal_never_touch_video_backend() {
    struct PanicBackendFactory;
    impl HostBackendFactory for PanicBackendFactory {
        fn create_session_io(
            &self,
        ) -> anyhow::Result<(Box<dyn ScreenCapturer>, Box<dyn InputInjector>)> {
            panic!("control-only session must never initialize capture/input backend");
        }
    }

    let host = HostEngine::start(
        HostConfig {
            device_id: "headless-only-host".into(),
            device_name: "Headless Only".into(),
            server: None,
            auth_token: None,
            direct_port: 0,
            direct_token: Some("ctrl-pin".into()),
            encoder_cfg: EncoderConfig {
                bitrate_bps: 1_000_000,
                max_fps: 15.0,
                skip_identical_frames: true,
                preference: CodecPreference::SoftwareOnly,
            },
            video_codec_preference: Default::default(),
            enable_lan_discovery: false,
            advertise_lan: false,
            privacy_blackout: true,
        },
        Arc::new(PanicBackendFactory),
    )
    .await
    .unwrap();

    // 1. FileTransfer mode connects over single TCP stream with 0x0 / empty decoder, and lists files.
    let (ft_handle, mut ft_events) = ViewerSession::connect_once_control_only(
        ConnectTarget::DirectLan {
            ip: "127.0.0.1".into(),
            port: host.direct_port(),
            direct_token: "ctrl-pin".into(),
        },
        relaydesk_proto::SessionMode::FileTransfer,
    )
    .await
    .unwrap();

    let tmp = std::env::temp_dir().join(format!("relaydesk-e2e-ctrlonly-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).unwrap();
    std::fs::write(tmp.join("hello.txt"), b"ok").unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let ViewerEvent::Connected {
            width,
            height,
            decoder_backend,
            ..
        } = tokio::time::timeout_at(deadline, ft_events.recv())
            .await
            .expect("timed out waiting for FileTransfer Connected")
            .unwrap()
        {
            assert_eq!((width, height), (0, 0));
            assert!(decoder_backend.is_empty());
            break;
        }
    }
    ft_handle.list_files(tmp.to_string_lossy().to_string());
    let mut found_hello = false;
    while !found_hello {
        if let ViewerEvent::FileList { entries, error, .. } =
            tokio::time::timeout_at(deadline, ft_events.recv())
                .await
                .expect("timed out waiting for FileList")
                .unwrap()
        {
            assert!(error.is_none(), "unexpected FileList error: {error:?}");
            found_hello = entries.iter().any(|e| e.name == "hello.txt");
        }
    }
    ft_handle.disconnect();

    // 2. Terminal mode connects over single TCP stream without touching capture/input backend.
    let (term_handle, mut term_events) = ViewerSession::connect_once_control_only(
        ConnectTarget::DirectLan {
            ip: "127.0.0.1".into(),
            port: host.direct_port(),
            direct_token: "ctrl-pin".into(),
        },
        relaydesk_proto::SessionMode::Terminal,
    )
    .await
    .unwrap();

    let mut term_connected = false;
    while !term_connected {
        if let ViewerEvent::Connected {
            width,
            height,
            decoder_backend,
            ..
        } = tokio::time::timeout_at(deadline, term_events.recv())
            .await
            .expect("timed out waiting for Terminal Connected")
            .unwrap()
        {
            assert_eq!((width, height), (0, 0));
            assert!(decoder_backend.is_empty());
            term_connected = true;
        }
    }
    term_handle.disconnect();

    host.stop_and_wait().await;
    let _ = std::fs::remove_dir_all(&tmp);
}
