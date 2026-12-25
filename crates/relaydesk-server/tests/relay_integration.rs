use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use relaydesk_proto::{
    AgentToServer, ControlMsg, CreateSessionRequest, CreateSessionResponse, DeviceListResponse,
    LoginRequest, LoginResponse, ServerToAgent, UnifiedKeyCode, VideoFrame, WireFrame,
};
use relaydesk_server::{build_router, db::Db, state::ServerState};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio_tungstenite::{connect_async, tungstenite::Message};

#[tokio::test]
async fn end_to_end_login_register_and_dual_channel_relay() {
    let db = Db::open_in_memory().unwrap();
    db.create_user("gewei", "secret1234").unwrap();
    let secret = db.load_or_create_jwt_secret().unwrap();
    let state = Arc::new(ServerState::new(db, secret));
    let app = build_router(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let base_http = format!("http://{addr}");
    let base_ws = format!("ws://{addr}");
    let http = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build(),
    );

    // 1. Login fails with wrong password, succeeds with valid credentials.
    let bad_status = {
        let http = http.clone();
        let url = format!("{base_http}/api/login");
        tokio::task::spawn_blocking(move || {
            http.post(&url)
                .send_json(&LoginRequest {
                    username: "gewei".into(),
                    password: "wrong".into(),
                })
                .unwrap()
                .status()
        })
        .await
        .unwrap()
    };
    assert_eq!(bad_status, 401);

    let login: LoginResponse = {
        let http = http.clone();
        let url = format!("{base_http}/api/login");
        tokio::task::spawn_blocking(move || {
            let mut resp = http
                .post(&url)
                .send_json(&LoginRequest {
                    username: "gewei".into(),
                    password: "secret1234".into(),
                })
                .unwrap();
            assert_eq!(resp.status(), 200);
            resp.body_mut().read_json().unwrap()
        })
        .await
        .unwrap()
    };
    assert_eq!(login.username, "gewei");

    // 2. Host agent connects over /ws/agent and registers device.
    let (mut agent_ws, _) = connect_async(format!("{base_ws}/ws/agent?token={}", login.token))
        .await
        .unwrap();
    let reg = serde_json::to_string(&AgentToServer::Register {
        device_id: "win10-work".into(),
        name: "Win10 Office".into(),
        os: "windows".into(),
        lan_addrs: vec!["192.168.1.50".into()],
        direct_port: Some(21121),
    })
    .unwrap();
    agent_ws.send(Message::Text(reg.into())).await.unwrap();

    let ack = agent_ws.next().await.unwrap().unwrap();
    let ack_msg: ServerToAgent = serde_json::from_str(&ack.into_text().unwrap()).unwrap();
    assert!(matches!(ack_msg, ServerToAgent::Registered { device_id } if device_id == "win10-work"));

    // 3. Viewer lists devices and sees Win10 Office online.
    let list: DeviceListResponse = {
        let http = http.clone();
        let url = format!("{base_http}/api/devices");
        let auth = format!("Bearer {}", login.token);
        tokio::task::spawn_blocking(move || {
            let mut resp = http.get(&url).header("Authorization", &auth).call().unwrap();
            assert_eq!(resp.status(), 200);
            resp.body_mut().read_json().unwrap()
        })
        .await
        .unwrap()
    };
    assert_eq!(list.devices.len(), 1);
    assert_eq!(list.devices[0].device_id, "win10-work");
    assert_eq!(list.devices[0].direct_port, Some(21121));

    // 4. Viewer requests session -> Host receives SessionInvite over /ws/agent.
    let session: CreateSessionResponse = {
        let http = http.clone();
        let url = format!("{base_http}/api/sessions");
        let auth = format!("Bearer {}", login.token);
        tokio::task::spawn_blocking(move || {
            let mut resp = http
                .post(&url)
                .header("Authorization", &auth)
                .send_json(&CreateSessionRequest {
                    target_device_id: "win10-work".into(),
                })
                .unwrap();
            assert_eq!(resp.status(), 200);
            resp.body_mut().read_json().unwrap()
        })
        .await
        .unwrap()
    };

    let invite_raw = agent_ws.next().await.unwrap().unwrap();
    let invite: ServerToAgent = serde_json::from_str(&invite_raw.into_text().unwrap()).unwrap();
    match invite {
        ServerToAgent::SessionInvite {
            session_id,
            session_token,
            viewer_name,
        } => {
            assert_eq!(session_id, session.session_id);
            assert_eq!(session_token, session.session_token);
            assert_eq!(viewer_name, "gewei");
        }
        other => panic!("unexpected agent message: {other:?}"),
    }

    // 5. Connect both peers on separate video and ctrl relay channels.
    let video_host_url = format!(
        "{base_ws}/ws/session/{}?role=host&ch=video&token={}",
        session.session_id, session.session_token
    );
    let video_viewer_url = format!(
        "{base_ws}/ws/session/{}?role=viewer&ch=video&token={}",
        session.session_id, session.session_token
    );
    let ctrl_host_url = format!(
        "{base_ws}/ws/session/{}?role=host&ch=ctrl&token={}",
        session.session_id, session.session_token
    );
    let ctrl_viewer_url = format!(
        "{base_ws}/ws/session/{}?role=viewer&ch=ctrl&token={}",
        session.session_id, session.session_token
    );

    let (mut vh, _) = connect_async(video_host_url).await.unwrap();
    let (mut vv, _) = connect_async(video_viewer_url).await.unwrap();
    let (mut ch, _) = connect_async(ctrl_host_url).await.unwrap();
    let (mut cv, _) = connect_async(ctrl_viewer_url).await.unwrap();

    // Host sends a VideoFrame -> Viewer receives exact frame.
    let vframe = WireFrame::Video(VideoFrame {
        width: 1920,
        height: 1080,
        keyframe: true,
        timestamp_ms: 999,
        data: Bytes::from_static(&[0, 0, 0, 1, 0x65, 0xAA, 0xBB]),
    });
    vh.send(Message::Binary(vframe.encode_bytes().unwrap()))
        .await
        .unwrap();
    let got_v = vv.next().await.unwrap().unwrap().into_data();
    assert_eq!(WireFrame::decode_bytes(got_v).unwrap(), vframe);

    // Viewer sends a KeyEvent -> Host receives exact control message.
    let cframe = WireFrame::Control(ControlMsg::KeyEvent {
        code: UnifiedKeyCode::Enter,
        down: true,
    });
    cv.send(Message::Binary(cframe.encode_bytes().unwrap()))
        .await
        .unwrap();
    let got_c = ch.next().await.unwrap().unwrap().into_data();
    assert_eq!(WireFrame::decode_bytes(got_c).unwrap(), cframe);

    server_handle.abort();
}

#[tokio::test]
async fn tenant_isolation_prevents_cross_user_device_access() {
    let db = Db::open_in_memory().unwrap();
    db.create_user("alice", "pass1234").unwrap();
    db.create_user("bob", "pass5678").unwrap();
    let secret = db.load_or_create_jwt_secret().unwrap();
    let state = Arc::new(ServerState::new(db, secret));
    let app = build_router(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let base_http = format!("http://{addr}");
    let base_ws = format!("ws://{addr}");
    let http = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build(),
    );

    let alice: LoginResponse = {
        let http = http.clone();
        let url = format!("{base_http}/api/login");
        tokio::task::spawn_blocking(move || {
            http.post(&url)
                .send_json(&LoginRequest {
                    username: "alice".into(),
                    password: "pass1234".into(),
                })
                .unwrap()
                .body_mut()
                .read_json()
                .unwrap()
        })
        .await
        .unwrap()
    };

    let bob: LoginResponse = {
        let http = http.clone();
        let url = format!("{base_http}/api/login");
        tokio::task::spawn_blocking(move || {
            http.post(&url)
                .send_json(&LoginRequest {
                    username: "bob".into(),
                    password: "pass5678".into(),
                })
                .unwrap()
                .body_mut()
                .read_json()
                .unwrap()
        })
        .await
        .unwrap()
    };

    let (mut alice_ws, _) = connect_async(format!("{base_ws}/ws/agent?token={}", alice.token))
        .await
        .unwrap();
    let reg = serde_json::to_string(&AgentToServer::Register {
        device_id: "alice-pc".into(),
        name: "Alice PC".into(),
        os: "linux".into(),
        lan_addrs: vec![],
        direct_port: None,
    })
    .unwrap();
    alice_ws.send(Message::Text(reg.into())).await.unwrap();
    let _ = alice_ws.next().await.unwrap().unwrap();

    // Bob must not see Alice's device or be allowed to open a session to it.
    let bob_devices: DeviceListResponse = {
        let http = http.clone();
        let url = format!("{base_http}/api/devices");
        let auth = format!("Bearer {}", bob.token);
        tokio::task::spawn_blocking(move || {
            http.get(&url)
                .header("Authorization", &auth)
                .call()
                .unwrap()
                .body_mut()
                .read_json()
                .unwrap()
        })
        .await
        .unwrap()
    };
    assert!(bob_devices.devices.is_empty());

    let denied_status = {
        let http = http.clone();
        let url = format!("{base_http}/api/sessions");
        let auth = format!("Bearer {}", bob.token);
        tokio::task::spawn_blocking(move || {
            http.post(&url)
                .header("Authorization", &auth)
                .send_json(&CreateSessionRequest {
                    target_device_id: "alice-pc".into(),
                })
                .unwrap()
                .status()
        })
        .await
        .unwrap()
    };
    assert_eq!(denied_status, 404);

    server_handle.abort();
}
