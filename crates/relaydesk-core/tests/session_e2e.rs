use anyhow::Result;
use relaydesk_core::{
    capture::ScreenCapturer,
    codec::{BgraFrame, EncoderConfig},
    host::{HostBackendFactory, HostConfig, HostEngine},
    input::InputInjector,
    transport::{TransportKind, api_client::RelayApiClient, ws_client::ServerEndpoint},
    viewer::{ViewerEvent, ViewerSession},
};
use relaydesk_proto::{ControlMsg, MouseButton, UnifiedKeyCode};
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
            enable_lan_discovery: false,
            advertise_lan: false,
        },
        factory,
    )
    .await
    .unwrap();

    let (viewer_handle, mut events) =
        ViewerSession::connect_direct_lan("127.0.0.1", host.direct_port(), "lan-pin-9999")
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
    db.create_user("gewei", "pass1234").unwrap();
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
        http_proxy: None,
    };
    let api = RelayApiClient::new(endpoint.clone()).unwrap();
    let login = api.login("gewei", "pass1234").await.unwrap();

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
            enable_lan_discovery: false,
            advertise_lan: false,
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

    let (viewer_handle, mut events) =
        ViewerSession::connect_via_relay(&api, &login.token, "relay-host-1")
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
