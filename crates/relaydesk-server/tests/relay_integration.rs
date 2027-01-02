use axum::{
    body::Body,
    extract::ConnectInfo,
    http::{Request, StatusCode},
};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use relaydesk_proto::{
    AgentToServer, ControlMsg, CreateSessionRequest, CreateSessionResponse, DeviceListResponse,
    LoginRequest, LoginResponse, ServerToAgent, UnifiedKeyCode, VideoFrame, WireFrame,
};
use relaydesk_server::{
    build_router, build_router_with_options,
    db::Db,
    serve_http,
    state::{ChannelState, PendingSession, SESSION_TTL, ServerState},
    tls,
};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Error as WsError, Message},
};
use tower::Service;

#[tokio::test]
async fn end_to_end_login_register_and_dual_channel_relay() {
    let db = Db::open_in_memory().unwrap();
    db.create_user("gewei", "Secret1234").unwrap();
    let secret = db.load_or_create_jwt_secret().unwrap();
    let state = Arc::new(ServerState::new(db, secret));
    let app = build_router(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        serve_http(listener, app, std::future::pending())
            .await
            .unwrap();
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
                    password: "Secret1234".into(),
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
                    supported_codecs: vec![
                        relaydesk_proto::VideoCodec::H265,
                        relaydesk_proto::VideoCodec::H264,
                    ],
                    mode: relaydesk_proto::SessionMode::Desktop,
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
            viewer_codecs,
            mode,
        } => {
            assert_eq!(session_id, session.session_id);
            assert_eq!(session_token, session.session_token);
            assert_eq!(viewer_name, "gewei");
            assert_eq!(mode, relaydesk_proto::SessionMode::Desktop);
            assert_eq!(
                viewer_codecs,
                vec![
                    relaydesk_proto::VideoCodec::H265,
                    relaydesk_proto::VideoCodec::H264,
                ]
            );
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
        codec: relaydesk_proto::VideoCodec::H265,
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
    db.create_user("alice", "Pass1234").unwrap();
    db.create_user("bob", "Pass5678").unwrap();
    let secret = db.load_or_create_jwt_secret().unwrap();
    let state = Arc::new(ServerState::new(db, secret));
    let app = build_router(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        serve_http(listener, app, std::future::pending())
            .await
            .unwrap();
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
                    password: "Pass1234".into(),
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
                    password: "Pass5678".into(),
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
                    supported_codecs: Vec::new(),
                    mode: relaydesk_proto::SessionMode::Desktop,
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

#[tokio::test]
async fn admin_webui_bootstrap_user_management_revocation_and_kick() {
    let db = Db::open_in_memory().unwrap();
    let secret = db.load_or_create_jwt_secret().unwrap();
    let state = Arc::new(ServerState::new(db, secret));
    let app = build_router(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        serve_http(listener, app, std::future::pending())
            .await
            .unwrap();
    });

    let base_http = format!("http://{addr}");
    let base_ws = format!("ws://{addr}");
    let http = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build(),
    );

    // 1. /admin serves embedded single-file HTML with security headers; status starts uninitialized.
    let (admin_status_code, xfo, html) = {
        let http = http.clone();
        let url = format!("{base_http}/admin");
        tokio::task::spawn_blocking(move || {
            let mut resp = http.get(&url).call().unwrap();
            let code = resp.status().as_u16();
            let xfo = resp
                .headers()
                .get("x-frame-options")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let body = resp.body_mut().read_to_string().unwrap();
            (code, xfo, body)
        })
        .await
        .unwrap()
    };
    assert_eq!(admin_status_code, 200);
    assert_eq!(xfo, "DENY");
    assert!(html.contains("RelayDesk"));

    let st0: Value = {
        let http = http.clone();
        let url = format!("{base_http}/api/admin/status");
        tokio::task::spawn_blocking(move || {
            http.get(&url)
                .call()
                .unwrap()
                .body_mut()
                .read_json()
                .unwrap()
        })
        .await
        .unwrap()
    };
    assert_eq!(st0["initialized"], json!(false));

    // 2. First bootstrap succeeds (201) and locks forever (second attempt -> 409).
    let (bs_code, bs_json): (u16, Value) = {
        let http = http.clone();
        let url = format!("{base_http}/api/admin/bootstrap");
        tokio::task::spawn_blocking(move || {
            let mut resp = http
                .post(&url)
                .send_json(json!({"username": "root", "password": "RootPass1"}))
                .unwrap();
            let code = resp.status().as_u16();
            let val = resp.body_mut().read_json().unwrap();
            (code, val)
        })
        .await
        .unwrap()
    };
    assert_eq!(bs_code, 201);
    assert_eq!(bs_json["is_admin"], json!(true));
    let admin_token = bs_json["token"].as_str().unwrap().to_string();

    let bs2_code = {
        let http = http.clone();
        let url = format!("{base_http}/api/admin/bootstrap");
        tokio::task::spawn_blocking(move || {
            http.post(&url)
                .send_json(json!({"username": "hacker", "password": "EvilPass1"}))
                .unwrap()
                .status()
                .as_u16()
        })
        .await
        .unwrap()
    };
    assert_eq!(bs2_code, 409);

    // 3. Last active admin cannot be disabled, demoted, or deleted (409).
    for (method, path, payload) in [
        ("PUT", "/api/admin/users/root/status", Some(json!({"disabled": true}))),
        ("PUT", "/api/admin/users/root/role", Some(json!({"is_admin": false}))),
        ("DELETE", "/api/admin/users/root", None),
    ] {
        let http = http.clone();
        let url = format!("{base_http}{path}");
        let auth = format!("Bearer {admin_token}");
        let code = tokio::task::spawn_blocking(move || match method {
            "PUT" => http
                .put(&url)
                .header("Authorization", &auth)
                .send_json(payload.unwrap())
                .unwrap()
                .status()
                .as_u16(),
            "DELETE" => http
                .delete(&url)
                .header("Authorization", &auth)
                .call()
                .unwrap()
                .status()
                .as_u16(),
            _ => unreachable!(),
        })
        .await
        .unwrap();
        assert_eq!(code, 409, "last admin must be protected for {method} {path}");
    }

    // 4. Admin creates regular user `bob`; `bob` cannot access admin APIs (403).
    let create_code = {
        let http = http.clone();
        let url = format!("{base_http}/api/admin/users");
        let auth = format!("Bearer {admin_token}");
        tokio::task::spawn_blocking(move || {
            http.post(&url)
                .header("Authorization", &auth)
                .send_json(json!({"username": "bob", "password": "BobPass1", "is_admin": false}))
                .unwrap()
                .status()
                .as_u16()
        })
        .await
        .unwrap()
    };
    assert_eq!(create_code, 201);

    let bob_login: LoginResponse = {
        let http = http.clone();
        let url = format!("{base_http}/api/login");
        tokio::task::spawn_blocking(move || {
            let mut resp = http
                .post(&url)
                .send_json(&LoginRequest {
                    username: "bob".into(),
                    password: "BobPass1".into(),
                })
                .unwrap();
            assert_eq!(resp.status(), 200);
            resp.body_mut().read_json().unwrap()
        })
        .await
        .unwrap()
    };

    let bob_admin_code = {
        let http = http.clone();
        let url = format!("{base_http}/api/admin/users");
        let auth = format!("Bearer {}", bob_login.token);
        tokio::task::spawn_blocking(move || {
            http.get(&url)
                .header("Authorization", &auth)
                .call()
                .unwrap()
                .status()
                .as_u16()
        })
        .await
        .unwrap()
    };
    assert_eq!(bob_admin_code, 403);

    // 5. Bob changes own password -> old token is immediately revoked (401), new token works.
    let new_bob_token: String = {
        let http = http.clone();
        let url = format!("{base_http}/api/me/password");
        let auth = format!("Bearer {}", bob_login.token);
        tokio::task::spawn_blocking(move || {
            let mut resp = http
                .post(&url)
                .header("Authorization", &auth)
                .send_json(json!({"current_password": "BobPass1", "new_password": "BobPass2"}))
                .unwrap();
            assert_eq!(resp.status(), 200);
            let val: Value = resp.body_mut().read_json().unwrap();
            val["token"].as_str().unwrap().to_string()
        })
        .await
        .unwrap()
    };

    let revoked_code = {
        let http = http.clone();
        let url = format!("{base_http}/api/devices");
        let auth = format!("Bearer {}", bob_login.token);
        tokio::task::spawn_blocking(move || {
            http.get(&url)
                .header("Authorization", &auth)
                .call()
                .unwrap()
                .status()
                .as_u16()
        })
        .await
        .unwrap()
    };
    assert_eq!(revoked_code, 401);

    // 6. Bob connects an agent; Admin sees it in /api/admin/devices and kicks it cleanly.
    let (mut bob_ws, _) = connect_async(format!("{base_ws}/ws/agent?token={new_bob_token}"))
        .await
        .unwrap();
    let reg = serde_json::to_string(&AgentToServer::Register {
        device_id: "bob-laptop".into(),
        name: "Bob Laptop".into(),
        os: "windows".into(),
        lan_addrs: vec!["192.168.1.77".into()],
        direct_port: Some(21121),
    })
    .unwrap();
    bob_ws.send(Message::Text(reg.into())).await.unwrap();
    let _ = bob_ws.next().await.unwrap().unwrap();

    let devs: Value = {
        let http = http.clone();
        let url = format!("{base_http}/api/admin/devices");
        let auth = format!("Bearer {admin_token}");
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
    assert_eq!(devs["devices"].as_array().unwrap().len(), 1);
    assert_eq!(devs["devices"][0]["owner"], json!("bob"));

    let kick_code = {
        let http = http.clone();
        let url = format!("{base_http}/api/admin/devices/bob/bob-laptop");
        let auth = format!("Bearer {admin_token}");
        tokio::task::spawn_blocking(move || {
            http.delete(&url)
                .header("Authorization", &auth)
                .call()
                .unwrap()
                .status()
                .as_u16()
        })
        .await
        .unwrap()
    };
    assert_eq!(kick_code, 204);
    // Agent socket closes immediately after kick.
    let closed = tokio::time::timeout(std::time::Duration::from_secs(2), bob_ws.next())
        .await
        .expect("kicked agent should close promptly");
    assert!(
        closed.is_none() || matches!(closed, Some(Ok(Message::Close(_))) | Some(Err(_))),
        "expected agent stream closure after kick, got: {closed:?}"
    );

    // 7. Admin disables bob -> bob's active token returns 403 and login returns 403.
    let dis_code = {
        let http = http.clone();
        let url = format!("{base_http}/api/admin/users/bob/status");
        let auth = format!("Bearer {admin_token}");
        tokio::task::spawn_blocking(move || {
            http.put(&url)
                .header("Authorization", &auth)
                .send_json(json!({"disabled": true}))
                .unwrap()
                .status()
                .as_u16()
        })
        .await
        .unwrap()
    };
    assert_eq!(dis_code, 200);

    let dis_api_code = {
        let http = http.clone();
        let url = format!("{base_http}/api/devices");
        let auth = format!("Bearer {new_bob_token}");
        tokio::task::spawn_blocking(move || {
            http.get(&url)
                .header("Authorization", &auth)
                .call()
                .unwrap()
                .status()
                .as_u16()
        })
        .await
        .unwrap()
    };
    assert_eq!(dis_api_code, 403);

    // 8. Admin deletes bob cleanly.
    let del_code = {
        let http = http.clone();
        let url = format!("{base_http}/api/admin/users/bob");
        let auth = format!("Bearer {admin_token}");
        tokio::task::spawn_blocking(move || {
            http.delete(&url)
                .header("Authorization", &auth)
                .call()
                .unwrap()
                .status()
                .as_u16()
        })
        .await
        .unwrap()
    };
    assert_eq!(del_code, 200);

    server_handle.abort();
}

#[tokio::test]
async fn login_rate_limiter_and_disabled_admin_ui_flag() {
    let db = Db::open_in_memory().unwrap();
    db.create_user_with_role("gewei", "GoodPass1", true).unwrap();
    let secret = db.load_or_create_jwt_secret().unwrap();
    let state = Arc::new(ServerState::new(db, secret));
    let app = build_router_with_options(state, false);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        serve_http(listener, app, std::future::pending())
            .await
            .unwrap();
    });

    let base_http = format!("http://{addr}");
    let http = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build(),
    );

    // --no-admin-ui disables /admin and /api/admin/status cleanly.
    for path in ["/admin", "/api/admin/status"] {
        let http = http.clone();
        let url = format!("{base_http}{path}");
        let code = tokio::task::spawn_blocking(move || {
            http.get(&url).call().unwrap().status().as_u16()
        })
        .await
        .unwrap();
        assert_eq!(code, 404);
    }

    // 10 consecutive wrong passwords from the same X-Real-IP trigger 429 on the 11th attempt.
    for attempt in 0..11 {
        let http = http.clone();
        let url = format!("{base_http}/api/login");
        let code = tokio::task::spawn_blocking(move || {
            http.post(&url)
                .header("X-Real-IP", "203.0.113.9")
                .send_json(&LoginRequest {
                    username: "gewei".into(),
                    password: "wrong".into(),
                })
                .unwrap()
                .status()
                .as_u16()
        })
        .await
        .unwrap();
        if attempt < 10 {
            assert_eq!(code, 401);
        } else {
            assert_eq!(code, 429);
        }
    }

    server_handle.abort();
}

async fn assert_ws_http_status(url: &str, expected: StatusCode) {
    let err = connect_async(url)
        .await
        .expect_err("expected websocket upgrade rejection");
    match err {
        WsError::Http(resp) => assert_eq!(
            resp.status(),
            expected,
            "unexpected HTTP rejection status for {url}"
        ),
        other => panic!("expected HTTP rejection {expected} for {url}, got: {other:?}"),
    }
}

async fn assert_ws_closed_promptly<S>(ws: &mut S, label: &str)
where
    S: futures_util::Stream<Item = Result<Message, WsError>> + Unpin,
{
    let next = tokio::time::timeout(Duration::from_secs(2), ws.next())
        .await
        .unwrap_or_else(|_| panic!("{label} should close promptly after kick"));
    assert!(
        next.is_none() || matches!(next, Some(Ok(Message::Close(_))) | Some(Err(_))),
        "expected {label} to close after kick, got: {next:?}"
    );
}

#[tokio::test]
async fn direct_mode_per_ip_rate_limiting_and_loopback_proxy_header_trust() {
    let db = Db::open_in_memory().unwrap();
    db.create_user("gewei", "GoodPass1").unwrap();
    let tls_mat = tls::load_or_create_self_signed(&db).unwrap();
    let secret = db.load_or_create_jwt_secret().unwrap();
    let state = Arc::new(ServerState::new(db, secret));
    let app = build_router(Arc::clone(&state));

    // Part A: Direct non-loopback peers (trust_proxy=false) MUST ignore spoofed proxy headers
    // and rate-limit per real peer IP (no global "direct" lockout across distinct clients).
    let mut direct_router = app.clone();
    let attacker_ip = "198.51.100.10";
    let victim_ip = "198.51.100.20";

    for attempt in 0..11u16 {
        let body = serde_json::to_vec(&LoginRequest {
            username: "gewei".into(),
            password: "wrong".into(),
        })
        .unwrap();
        let peer: SocketAddr = format!("{attacker_ip}:{}", 40000 + attempt).parse().unwrap();
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/login")
            .header("content-type", "application/json")
            // Attempt to rotate spoofed proxy headers on every request.
            .header("x-real-ip", format!("192.0.2.{}", attempt + 1))
            .header("x-forwarded-for", format!("198.18.0.{}", attempt + 1))
            .body(Body::from(body))
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));

        let resp = direct_router.call(req).await.unwrap();
        if attempt < 10 {
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        } else {
            assert_eq!(
                resp.status(),
                StatusCode::TOO_MANY_REQUESTS,
                "rotating X-Real-IP/X-Forwarded-For must not bypass direct-mode per-IP rate limit"
            );
        }
    }

    // A separate direct peer without proxy headers MUST still be able to log in (no shared "direct" bucket).
    {
        let body = serde_json::to_vec(&LoginRequest {
            username: "gewei".into(),
            password: "GoodPass1".into(),
        })
        .unwrap();
        let peer: SocketAddr = format!("{victim_ip}:51234").parse().unwrap();
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/login")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));

        let resp = direct_router.call(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "another direct peer must not be locked out by attacker's failures"
        );
    }

    // Part B: Plain HTTP over loopback (`serve_http`) automatically trusts X-Real-IP (Mode A Caddy).
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let http_app = app.clone();
    let http_handle = tokio::spawn(async move {
        serve_http(http_listener, http_app, std::future::pending())
            .await
            .unwrap();
    });

    let http = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build(),
    );
    let http_login_url = format!("http://{http_addr}/api/login");

    for attempt in 0..11 {
        let http = http.clone();
        let url = http_login_url.clone();
        let code = tokio::task::spawn_blocking(move || {
            http.post(&url)
                .header("X-Real-IP", "203.0.113.10")
                .send_json(&LoginRequest {
                    username: "gewei".into(),
                    password: "wrong".into(),
                })
                .unwrap()
                .status()
                .as_u16()
        })
        .await
        .unwrap();
        assert_eq!(code, if attempt < 10 { 401 } else { 429 });
    }

    // Another proxied client IP and direct loopback (no header) remain unaffected.
    for header_ip in [Some("203.0.113.11"), None] {
        let http = http.clone();
        let url = http_login_url.clone();
        let code = tokio::task::spawn_blocking(move || {
            let mut req = http.post(&url);
            if let Some(ip) = header_ip {
                req = req.header("X-Real-IP", ip);
            }
            req.send_json(&LoginRequest {
                username: "gewei".into(),
                password: "GoodPass1".into(),
            })
            .unwrap()
            .status()
            .as_u16()
        })
        .await
        .unwrap();
        assert_eq!(code, 200, "unexpected lockout for header_ip={header_ip:?}");
    }

    // Part C: Native TLS (`tls::serve_tls`) inserts ConnectInfo(peer_addr) into request extensions.
    let tls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tls_addr = tls_listener.local_addr().unwrap();
    let tls_handle = tokio::spawn(async move {
        tls::serve_tls(tls_listener, tls_mat.acceptor, app, std::future::pending())
            .await
            .unwrap();
    });

    let https = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .disable_verification(true)
                    .build(),
            )
            .build(),
    );
    let https_login_url = format!("https://{tls_addr}/api/login");

    for attempt in 0..11 {
        let https = https.clone();
        let url = https_login_url.clone();
        let code = tokio::task::spawn_blocking(move || {
            https
                .post(&url)
                .header("X-Real-IP", "203.0.113.90")
                .send_json(&LoginRequest {
                    username: "gewei".into(),
                    password: "wrong".into(),
                })
                .unwrap()
                .status()
                .as_u16()
        })
        .await
        .unwrap();
        assert_eq!(code, if attempt < 10 { 401 } else { 429 });
    }

    let tls_other_ok = {
        let https = https.clone();
        let url = https_login_url.clone();
        tokio::task::spawn_blocking(move || {
            https
                .post(&url)
                .header("X-Real-IP", "203.0.113.91")
                .send_json(&LoginRequest {
                    username: "gewei".into(),
                    password: "GoodPass1".into(),
                })
                .unwrap()
                .status()
                .as_u16()
        })
        .await
        .unwrap()
    };
    assert_eq!(
        tls_other_ok, 200,
        "serve_tls must inject ConnectInfo so loopback proxy headers stay per-client"
    );

    // Part D: --trust-proxy=true honors X-Forwarded-For from non-loopback proxies.
    let db_tp = Db::open_in_memory().unwrap();
    db_tp.create_user("gewei", "GoodPass1").unwrap();
    let secret_tp = db_tp.load_or_create_jwt_secret().unwrap();
    let state_tp = Arc::new(ServerState::new(db_tp, secret_tp).with_trust_proxy(true));
    let mut tp_router = build_router(state_tp);
    let proxy_peer: SocketAddr = "10.0.0.5:39000".parse().unwrap();

    for attempt in 0..11 {
        let body = serde_json::to_vec(&LoginRequest {
            username: "gewei".into(),
            password: "wrong".into(),
        })
        .unwrap();
        let mut req = Request::builder()
            .method("POST")
            .uri("/api/login")
            .header("content-type", "application/json")
            .header("x-forwarded-for", "203.0.113.77, 10.0.0.5")
            .body(Body::from(body))
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(proxy_peer));
        let resp = tp_router.call(req).await.unwrap();
        assert_eq!(
            resp.status(),
            if attempt < 10 {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::TOO_MANY_REQUESTS
            }
        );
    }

    let body = serde_json::to_vec(&LoginRequest {
        username: "gewei".into(),
        password: "GoodPass1".into(),
    })
    .unwrap();
    let mut req = Request::builder()
        .method("POST")
        .uri("/api/login")
        .header("content-type", "application/json")
        .header("x-forwarded-for", "203.0.113.88, 10.0.0.5")
        .body(Body::from(body))
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(proxy_peer));
    assert_eq!(tp_router.call(req).await.unwrap().status(), StatusCode::OK);

    http_handle.abort();
    tls_handle.abort();
}

#[tokio::test]
async fn session_ttl_expiry_and_post_pair_replay_rejection() {
    let db = Db::open_in_memory().unwrap();
    db.create_user("gewei", "Secret1234").unwrap();
    let secret = db.load_or_create_jwt_secret().unwrap();
    let state = Arc::new(ServerState::new(db, secret));
    let app = build_router(Arc::clone(&state));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        serve_http(listener, app, std::future::pending())
            .await
            .unwrap();
    });

    let base_http = format!("http://{addr}");
    let base_ws = format!("ws://{addr}");
    let http = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build(),
    );

    // 1. Expired session MUST be rejected directly by /ws/session even without a sweep.
    {
        let mut sessions = state.sessions.write().await;
        sessions.insert(
            "expired-sess".into(),
            PendingSession {
                owner: "gewei".into(),
                target_device_id: "dev-1".into(),
                session_token: "expired-tok".into(),
                mode: relaydesk_proto::SessionMode::Desktop,
                created_at: Instant::now() - SESSION_TTL - Duration::from_secs(2),
                video: ChannelState::default(),
                ctrl: ChannelState::default(),
            },
        );
    }
    assert_ws_http_status(
        &format!("{base_ws}/ws/session/expired-sess?role=host&ch=ctrl&token=expired-tok"),
        StatusCode::NOT_FOUND,
    )
    .await;
    assert!(
        state.sessions.read().await.get("expired-sess").is_none(),
        "expired session must be evicted on access"
    );

    // 2. Login, register agent, and create a fresh session.
    let login: LoginResponse = {
        let http = http.clone();
        let url = format!("{base_http}/api/login");
        tokio::task::spawn_blocking(move || {
            http.post(&url)
                .send_json(&LoginRequest {
                    username: "gewei".into(),
                    password: "Secret1234".into(),
                })
                .unwrap()
                .body_mut()
                .read_json()
                .unwrap()
        })
        .await
        .unwrap()
    };

    let (mut agent_ws, _) = connect_async(format!("{base_ws}/ws/agent?token={}", login.token))
        .await
        .unwrap();
    let reg = serde_json::to_string(&AgentToServer::Register {
        device_id: "dev-replay".into(),
        name: "Replay Box".into(),
        os: "linux".into(),
        lan_addrs: vec![],
        direct_port: None,
    })
    .unwrap();
    agent_ws.send(Message::Text(reg.into())).await.unwrap();
    let _ = agent_ws.next().await.unwrap().unwrap();

    let session: CreateSessionResponse = {
        let http = http.clone();
        let url = format!("{base_http}/api/sessions");
        let auth = format!("Bearer {}", login.token);
        tokio::task::spawn_blocking(move || {
            http.post(&url)
                .header("Authorization", &auth)
                .send_json(&CreateSessionRequest {
                    target_device_id: "dev-replay".into(),
                    supported_codecs: Vec::new(),
                    mode: relaydesk_proto::SessionMode::Desktop,
                })
                .unwrap()
                .body_mut()
                .read_json()
                .unwrap()
        })
        .await
        .unwrap()
    };
    let _ = agent_ws.next().await.unwrap().unwrap();

    let ctrl_host_url = format!(
        "{base_ws}/ws/session/{}?role=host&ch=ctrl&token={}",
        session.session_id, session.session_token
    );
    let ctrl_viewer_url = format!(
        "{base_ws}/ws/session/{}?role=viewer&ch=ctrl&token={}",
        session.session_id, session.session_token
    );
    let video_host_url = format!(
        "{base_ws}/ws/session/{}?role=host&ch=video&token={}",
        session.session_id, session.session_token
    );
    let video_viewer_url = format!(
        "{base_ws}/ws/session/{}?role=viewer&ch=video&token={}",
        session.session_id, session.session_token
    );

    // Pair ctrl channel first and verify traffic flows.
    let (mut ch, _) = connect_async(&ctrl_host_url).await.unwrap();
    let (mut cv, _) = connect_async(&ctrl_viewer_url).await.unwrap();
    let cframe = WireFrame::Control(ControlMsg::Ping(42));
    cv.send(Message::Binary(cframe.encode_bytes().unwrap()))
        .await
        .unwrap();
    let got = ch.next().await.unwrap().unwrap().into_data();
    assert_eq!(WireFrame::decode_bytes(got).unwrap(), cframe);

    // While video is not yet paired, replaying ctrl with either role MUST be rejected (409).
    assert_ws_http_status(&ctrl_host_url, StatusCode::CONFLICT).await;
    assert_ws_http_status(&ctrl_viewer_url, StatusCode::CONFLICT).await;

    // Now pair video channel and verify traffic flows.
    let (mut vh, _) = connect_async(&video_host_url).await.unwrap();
    let (mut vv, _) = connect_async(&video_viewer_url).await.unwrap();
    let vframe = WireFrame::Video(VideoFrame {
        codec: relaydesk_proto::VideoCodec::H264,
        width: 640,
        height: 480,
        keyframe: true,
        timestamp_ms: 7,
        data: Bytes::from_static(&[0, 0, 0, 1, 0x65]),
    });
    vh.send(Message::Binary(vframe.encode_bytes().unwrap()))
        .await
        .unwrap();
    let got_v = vv.next().await.unwrap().unwrap().into_data();
    assert_eq!(WireFrame::decode_bytes(got_v).unwrap(), vframe);

    // Once both channels are paired, PendingSession MUST be removed and all replays return 404.
    assert!(
        state.sessions.read().await.is_empty(),
        "PendingSession must be removed once both ctrl and video channels are paired"
    );
    assert_ws_http_status(&video_host_url, StatusCode::NOT_FOUND).await;
    assert_ws_http_status(&ctrl_viewer_url, StatusCode::NOT_FOUND).await;

    server_handle.abort();
}

#[tokio::test]
async fn active_relay_bridges_terminated_on_kick_device_and_kick_user() {
    let db = Db::open_in_memory().unwrap();
    db.create_user_with_role("root", "RootPass1", true).unwrap();
    db.create_user_with_role("alice", "AlicePass1", false)
        .unwrap();
    let secret = db.load_or_create_jwt_secret().unwrap();
    let state = Arc::new(ServerState::new(db, secret));
    let app = build_router(Arc::clone(&state));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        serve_http(listener, app, std::future::pending())
            .await
            .unwrap();
    });

    let base_http = format!("http://{addr}");
    let base_ws = format!("ws://{addr}");
    let http = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build(),
    );

    let root_login: LoginResponse = {
        let http = http.clone();
        let url = format!("{base_http}/api/login");
        tokio::task::spawn_blocking(move || {
            http.post(&url)
                .send_json(&LoginRequest {
                    username: "root".into(),
                    password: "RootPass1".into(),
                })
                .unwrap()
                .body_mut()
                .read_json()
                .unwrap()
        })
        .await
        .unwrap()
    };
    let alice_login: LoginResponse = {
        let http = http.clone();
        let url = format!("{base_http}/api/login");
        tokio::task::spawn_blocking(move || {
            http.post(&url)
                .send_json(&LoginRequest {
                    username: "alice".into(),
                    password: "AlicePass1".into(),
                })
                .unwrap()
                .body_mut()
                .read_json()
                .unwrap()
        })
        .await
        .unwrap()
    };

    // Connect two agents for alice: dev-1 and dev-2.
    let (mut agent1, _) = connect_async(format!("{base_ws}/ws/agent?token={}", alice_login.token))
        .await
        .unwrap();
    let (mut agent2, _) = connect_async(format!("{base_ws}/ws/agent?token={}", alice_login.token))
        .await
        .unwrap();
    for (ws, dev_id) in [(&mut agent1, "dev-1"), (&mut agent2, "dev-2")] {
        let reg = serde_json::to_string(&AgentToServer::Register {
            device_id: dev_id.into(),
            name: dev_id.into(),
            os: "linux".into(),
            lan_addrs: vec![],
            direct_port: None,
        })
        .unwrap();
        ws.send(Message::Text(reg.into())).await.unwrap();
        let _ = ws.next().await.unwrap().unwrap();
    }

    // Part A: Active dual-channel relay on dev-1 is terminated immediately by kick_device.
    let sess1: CreateSessionResponse = {
        let http = http.clone();
        let url = format!("{base_http}/api/sessions");
        let auth = format!("Bearer {}", alice_login.token);
        tokio::task::spawn_blocking(move || {
            http.post(&url)
                .header("Authorization", &auth)
                .send_json(&CreateSessionRequest {
                    target_device_id: "dev-1".into(),
                    supported_codecs: Vec::new(),
                    mode: relaydesk_proto::SessionMode::Desktop,
                })
                .unwrap()
                .body_mut()
                .read_json()
                .unwrap()
        })
        .await
        .unwrap()
    };
    let _ = agent1.next().await.unwrap().unwrap();

    let (mut ch1, _) = connect_async(format!(
        "{base_ws}/ws/session/{}?role=host&ch=ctrl&token={}",
        sess1.session_id, sess1.session_token
    ))
    .await
    .unwrap();
    let (mut cv1, _) = connect_async(format!(
        "{base_ws}/ws/session/{}?role=viewer&ch=ctrl&token={}",
        sess1.session_id, sess1.session_token
    ))
    .await
    .unwrap();
    let (mut vh1, _) = connect_async(format!(
        "{base_ws}/ws/session/{}?role=host&ch=video&token={}",
        sess1.session_id, sess1.session_token
    ))
    .await
    .unwrap();
    let (mut vv1, _) = connect_async(format!(
        "{base_ws}/ws/session/{}?role=viewer&ch=video&token={}",
        sess1.session_id, sess1.session_token
    ))
    .await
    .unwrap();

    // Prove both ctrl and video bridges are live before kick_device.
    let ping = WireFrame::Control(ControlMsg::Ping(1))
        .encode_bytes()
        .unwrap();
    cv1.send(Message::Binary(ping.clone())).await.unwrap();
    assert_eq!(ch1.next().await.unwrap().unwrap().into_data(), ping);

    let keyframe = WireFrame::Video(VideoFrame {
        codec: relaydesk_proto::VideoCodec::H264,
        width: 320,
        height: 240,
        keyframe: true,
        timestamp_ms: 1,
        data: Bytes::from_static(&[0, 0, 0, 1, 0x65]),
    })
    .encode_bytes()
    .unwrap();
    vh1.send(Message::Binary(keyframe.clone())).await.unwrap();
    assert_eq!(vv1.next().await.unwrap().unwrap().into_data(), keyframe);

    assert_eq!(state.active_relay_channels.load(Ordering::Relaxed), 2);
    assert_eq!(state.active_bridges.lock().unwrap().len(), 2);

    // Admin kicks dev-1 -> agent1 AND all 4 live relay sockets close immediately!
    let kick_code = {
        let http = http.clone();
        let url = format!("{base_http}/api/admin/devices/alice/dev-1");
        let auth = format!("Bearer {}", root_login.token);
        tokio::task::spawn_blocking(move || {
            http.delete(&url)
                .header("Authorization", &auth)
                .call()
                .unwrap()
                .status()
                .as_u16()
        })
        .await
        .unwrap()
    };
    assert_eq!(kick_code, 204);

    assert_ws_closed_promptly(&mut agent1, "agent1").await;
    assert_ws_closed_promptly(&mut ch1, "ctrl host 1").await;
    assert_ws_closed_promptly(&mut cv1, "ctrl viewer 1").await;
    assert_ws_closed_promptly(&mut vh1, "video host 1").await;
    assert_ws_closed_promptly(&mut vv1, "video viewer 1").await;

    // Registry and active channel counter MUST be cleaned up promptly.
    for _ in 0..40 {
        if state.active_relay_channels.load(Ordering::Relaxed) == 0
            && state.active_bridges.lock().unwrap().is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(state.active_relay_channels.load(Ordering::Relaxed), 0);
    assert!(state.active_bridges.lock().unwrap().is_empty());

    // Part B: Active dual-channel relay on dev-2 is terminated immediately by kick_user (disable).
    let sess2: CreateSessionResponse = {
        let http = http.clone();
        let url = format!("{base_http}/api/sessions");
        let auth = format!("Bearer {}", alice_login.token);
        tokio::task::spawn_blocking(move || {
            http.post(&url)
                .header("Authorization", &auth)
                .send_json(&CreateSessionRequest {
                    target_device_id: "dev-2".into(),
                    supported_codecs: Vec::new(),
                    mode: relaydesk_proto::SessionMode::Desktop,
                })
                .unwrap()
                .body_mut()
                .read_json()
                .unwrap()
        })
        .await
        .unwrap()
    };
    let _ = agent2.next().await.unwrap().unwrap();

    let (mut ch2, _) = connect_async(format!(
        "{base_ws}/ws/session/{}?role=host&ch=ctrl&token={}",
        sess2.session_id, sess2.session_token
    ))
    .await
    .unwrap();
    let (mut cv2, _) = connect_async(format!(
        "{base_ws}/ws/session/{}?role=viewer&ch=ctrl&token={}",
        sess2.session_id, sess2.session_token
    ))
    .await
    .unwrap();
    let (mut vh2, _) = connect_async(format!(
        "{base_ws}/ws/session/{}?role=host&ch=video&token={}",
        sess2.session_id, sess2.session_token
    ))
    .await
    .unwrap();
    let (mut vv2, _) = connect_async(format!(
        "{base_ws}/ws/session/{}?role=viewer&ch=video&token={}",
        sess2.session_id, sess2.session_token
    ))
    .await
    .unwrap();

    cv2.send(Message::Binary(ping.clone())).await.unwrap();
    assert_eq!(ch2.next().await.unwrap().unwrap().into_data(), ping);
    vh2.send(Message::Binary(keyframe.clone())).await.unwrap();
    assert_eq!(vv2.next().await.unwrap().unwrap().into_data(), keyframe);

    assert_eq!(state.active_relay_channels.load(Ordering::Relaxed), 2);

    // Admin disables alice -> calls kick_user -> agent2 AND all 4 live relay sockets close immediately!
    let dis_code = {
        let http = http.clone();
        let url = format!("{base_http}/api/admin/users/alice/status");
        let auth = format!("Bearer {}", root_login.token);
        tokio::task::spawn_blocking(move || {
            http.put(&url)
                .header("Authorization", &auth)
                .send_json(json!({"disabled": true}))
                .unwrap()
                .status()
                .as_u16()
        })
        .await
        .unwrap()
    };
    assert_eq!(dis_code, 200);

    assert_ws_closed_promptly(&mut agent2, "agent2").await;
    assert_ws_closed_promptly(&mut ch2, "ctrl host 2").await;
    assert_ws_closed_promptly(&mut cv2, "ctrl viewer 2").await;
    assert_ws_closed_promptly(&mut vh2, "video host 2").await;
    assert_ws_closed_promptly(&mut vv2, "video viewer 2").await;

    for _ in 0..40 {
        if state.active_relay_channels.load(Ordering::Relaxed) == 0
            && state.active_bridges.lock().unwrap().is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(state.active_relay_channels.load(Ordering::Relaxed), 0);
    assert!(state.active_bridges.lock().unwrap().is_empty());

    server_handle.abort();
}

#[tokio::test]
async fn ws_agent_reregister_replaces_old_device_id_without_leak_or_self_kick() {
    let db = Db::open_in_memory().unwrap();
    db.create_user("gewei", "Secret1234").unwrap();
    let secret = db.load_or_create_jwt_secret().unwrap();
    let state = Arc::new(ServerState::new(db, secret));
    let app = build_router(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        serve_http(listener, app, std::future::pending())
            .await
            .unwrap();
    });

    let base_http = format!("http://{addr}");
    let base_ws = format!("ws://{addr}");
    let http = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build(),
    );

    let login: LoginResponse = {
        let http = http.clone();
        let url = format!("{base_http}/api/login");
        tokio::task::spawn_blocking(move || {
            http.post(&url)
                .send_json(&LoginRequest {
                    username: "gewei".into(),
                    password: "Secret1234".into(),
                })
                .unwrap()
                .body_mut()
                .read_json()
                .unwrap()
        })
        .await
        .unwrap()
    };

    let (mut agent_ws, _) = connect_async(format!("{base_ws}/ws/agent?token={}", login.token))
        .await
        .unwrap();

    // Register initial device_id.
    let reg1 = serde_json::to_string(&AgentToServer::Register {
        device_id: "dev-old".into(),
        name: "Old Name".into(),
        os: "linux".into(),
        lan_addrs: vec![],
        direct_port: None,
    })
    .unwrap();
    agent_ws.send(Message::Text(reg1.into())).await.unwrap();
    let ack1: ServerToAgent =
        serde_json::from_str(&agent_ws.next().await.unwrap().unwrap().into_text().unwrap())
            .unwrap();
    assert!(matches!(ack1, ServerToAgent::Registered { device_id } if device_id == "dev-old"));

    // Re-register with a DIFFERENT device_id on the same WS connection -> old entry removed!
    let reg2 = serde_json::to_string(&AgentToServer::Register {
        device_id: "dev-new".into(),
        name: "New Name".into(),
        os: "linux".into(),
        lan_addrs: vec![],
        direct_port: None,
    })
    .unwrap();
    agent_ws.send(Message::Text(reg2.into())).await.unwrap();
    let ack2: ServerToAgent =
        serde_json::from_str(&agent_ws.next().await.unwrap().unwrap().into_text().unwrap())
            .unwrap();
    assert!(matches!(ack2, ServerToAgent::Registered { device_id } if device_id == "dev-new"));

    // Re-register with the SAME device_id on the same WS connection -> must NOT self-kick!
    let reg3 = serde_json::to_string(&AgentToServer::Register {
        device_id: "dev-new".into(),
        name: "Updated Name".into(),
        os: "linux".into(),
        lan_addrs: vec!["192.168.1.9".into()],
        direct_port: Some(21121),
    })
    .unwrap();
    agent_ws.send(Message::Text(reg3.into())).await.unwrap();
    let ack3: ServerToAgent =
        serde_json::from_str(&agent_ws.next().await.unwrap().unwrap().into_text().unwrap())
            .unwrap();
    assert!(matches!(ack3, ServerToAgent::Registered { device_id } if device_id == "dev-new"));

    // Connection stays alive and responds to Heartbeat with Pong.
    let hb = serde_json::to_string(&AgentToServer::Heartbeat).unwrap();
    agent_ws.send(Message::Text(hb.into())).await.unwrap();
    let pong: ServerToAgent =
        serde_json::from_str(&agent_ws.next().await.unwrap().unwrap().into_text().unwrap())
            .unwrap();
    assert!(matches!(pong, ServerToAgent::Pong));

    let list: DeviceListResponse = {
        let http = http.clone();
        let url = format!("{base_http}/api/devices");
        let auth = format!("Bearer {}", login.token);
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
    assert_eq!(list.devices.len(), 1);
    assert_eq!(list.devices[0].device_id, "dev-new");
    assert_eq!(list.devices[0].name, "Updated Name");

    server_handle.abort();
}

#[tokio::test]
async fn create_session_filters_lan_addrs_by_peer_public_ip() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let db = Db::open_in_memory().unwrap();
    db.create_user("gewei", "GoodPass1").unwrap();
    let state = Arc::new(ServerState::new(db, b"secret-key-for-public-ip-test".to_vec()));
    let app = build_router(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        serve_http(listener, app, std::future::pending())
            .await
            .unwrap();
    });

    let base_http = format!("http://{addr}");
    let base_ws = format!("ws://{addr}");
    let http = ureq::Agent::new_with_config(ureq::Agent::config_builder().build());

    let login: LoginResponse = {
        let http = http.clone();
        let url = format!("{base_http}/api/login");
        tokio::task::spawn_blocking(move || {
            http.post(&url)
                .send_json(&LoginRequest {
                    username: "gewei".into(),
                    password: "GoodPass1".into(),
                })
                .unwrap()
                .body_mut()
                .read_json()
                .unwrap()
        })
        .await
        .unwrap()
    };

    // Host registers through loopback reverse proxy reporting public IP 198.51.100.10.
    let mut agent_req = format!("{base_ws}/ws/agent")
        .into_client_request()
        .unwrap();
    agent_req.headers_mut().insert(
        "Authorization",
        format!("Bearer {}", login.token).parse().unwrap(),
    );
    agent_req
        .headers_mut()
        .insert("X-Real-IP", "198.51.100.10".parse().unwrap());
    let (mut agent_ws, _) = tokio_tungstenite::connect_async(agent_req).await.unwrap();
    let reg = serde_json::to_string(&AgentToServer::Register {
        device_id: "office-win10".into(),
        name: "Office Win10".into(),
        os: "windows".into(),
        lan_addrs: vec!["192.168.1.50".into()],
        direct_port: Some(21121),
    })
    .unwrap();
    agent_ws.send(Message::Text(reg.into())).await.unwrap();
    let _ack = agent_ws.next().await.unwrap().unwrap();

    let create_from_ip = |viewer_ip: &'static str| {
        let http = http.clone();
        let url = format!("{base_http}/api/sessions");
        let auth = format!("Bearer {}", login.token);
        tokio::task::spawn_blocking(move || {
            http.post(&url)
                .header("Authorization", &auth)
                .header("X-Real-IP", viewer_ip)
                .send_json(&CreateSessionRequest {
                    target_device_id: "office-win10".into(),
                    supported_codecs: Vec::new(),
                    mode: relaydesk_proto::SessionMode::Desktop,
                })
                .unwrap()
                .body_mut()
                .read_json::<CreateSessionResponse>()
                .unwrap()
        })
    };

    // 1. Different public IP (e.g. Android 4G/5G or home Wi-Fi): LAN hints omitted for 0 ms WSS dial.
    let remote_sess = create_from_ip("203.0.113.88").await.unwrap();
    assert!(remote_sess.target_lan_addrs.is_empty());
    assert_eq!(remote_sess.target_direct_port, None);

    // 2. Same public IP (same office/home NAT): LAN hints preserved for zero-relay direct upgrade.
    let local_sess = create_from_ip("198.51.100.10").await.unwrap();
    assert_eq!(local_sess.target_lan_addrs, vec!["192.168.1.50".to_string()]);
    assert_eq!(local_sess.target_direct_port, Some(21121));

    server_handle.abort();
}

#[tokio::test]
async fn ctrl_only_session_pairs_without_video_and_rejects_video_channel() {
    let db = Db::open_in_memory().unwrap();
    db.create_user("gewei", "GoodPass1").unwrap();
    let state = Arc::new(ServerState::new(db, b"secret-key-for-ctrl-only-test".to_vec()));
    let app = build_router(Arc::clone(&state));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        serve_http(listener, app, std::future::pending())
            .await
            .unwrap();
    });

    let base_http = format!("http://{addr}");
    let base_ws = format!("ws://{addr}");
    let http = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build(),
    );

    let login: LoginResponse = {
        let http = http.clone();
        let url = format!("{base_http}/api/login");
        tokio::task::spawn_blocking(move || {
            http.post(&url)
                .send_json(&LoginRequest {
                    username: "gewei".into(),
                    password: "GoodPass1".into(),
                })
                .unwrap()
                .body_mut()
                .read_json()
                .unwrap()
        })
        .await
        .unwrap()
    };

    let (mut agent_ws, _) = connect_async(format!("{base_ws}/ws/agent?token={}", login.token))
        .await
        .unwrap();
    let reg = serde_json::to_string(&AgentToServer::Register {
        device_id: "headless-linux".into(),
        name: "Headless Linux".into(),
        os: "linux".into(),
        lan_addrs: Vec::new(),
        direct_port: None,
    })
    .unwrap();
    agent_ws.send(Message::Text(reg.into())).await.unwrap();
    let _ack = agent_ws.next().await.unwrap().unwrap();

    let sess: CreateSessionResponse = {
        let http = http.clone();
        let url = format!("{base_http}/api/sessions");
        let auth = format!("Bearer {}", login.token);
        tokio::task::spawn_blocking(move || {
            http.post(&url)
                .header("Authorization", &auth)
                .send_json(&CreateSessionRequest {
                    target_device_id: "headless-linux".into(),
                    supported_codecs: Vec::new(),
                    mode: relaydesk_proto::SessionMode::Terminal,
                })
                .unwrap()
                .body_mut()
                .read_json()
                .unwrap()
        })
        .await
        .unwrap()
    };
    assert_eq!(sess.mode, relaydesk_proto::SessionMode::Terminal);

    let invite_raw = agent_ws.next().await.unwrap().unwrap();
    let invite: ServerToAgent = serde_json::from_str(&invite_raw.into_text().unwrap()).unwrap();
    assert!(matches!(
        invite,
        ServerToAgent::SessionInvite {
            mode: relaydesk_proto::SessionMode::Terminal,
            ..
        }
    ));

    // Video channel must be rejected with HTTP 400 on ctrl-only sessions.
    let video_err = connect_async(format!(
        "{base_ws}/ws/session/{}?role=viewer&ch=video&token={}",
        sess.session_id, sess.session_token
    ))
    .await
    .expect_err("video channel must be rejected for Terminal mode");
    match video_err {
        tokio_tungstenite::tungstenite::Error::Http(resp) => {
            assert_eq!(resp.status(), 400);
        }
        other => panic!("expected HTTP 400 for video channel, got {other:?}"),
    }

    // Pairing only `ctrl` completes pairing, relays messages, and evicts the pending session.
    let (mut h_ctrl, _) = connect_async(format!(
        "{base_ws}/ws/session/{}?role=host&ch=ctrl&token={}",
        sess.session_id, sess.session_token
    ))
    .await
    .unwrap();
    let (mut v_ctrl, _) = connect_async(format!(
        "{base_ws}/ws/session/{}?role=viewer&ch=ctrl&token={}",
        sess.session_id, sess.session_token
    ))
    .await
    .unwrap();

    let ping = WireFrame::Control(ControlMsg::Ping(77))
        .encode_bytes()
        .unwrap();
    v_ctrl.send(Message::Binary(ping.clone())).await.unwrap();
    assert_eq!(h_ctrl.next().await.unwrap().unwrap().into_data(), ping);
    assert!(
        state.sessions.read().await.is_empty(),
        "ctrl-only session should be evicted immediately once ctrl pairs"
    );

    server_handle.abort();
}
