use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use relaydesk_proto::{
    AgentToServer, ControlMsg, CreateSessionRequest, CreateSessionResponse, DeviceListResponse,
    LoginRequest, LoginResponse, ServerToAgent, UnifiedKeyCode, VideoFrame, WireFrame,
};
use relaydesk_server::{build_router, build_router_with_options, db::Db, state::ServerState};
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio_tungstenite::{connect_async, tungstenite::Message};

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
    db.create_user("alice", "Pass1234").unwrap();
    db.create_user("bob", "Pass5678").unwrap();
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
        axum::serve(listener, app).await.unwrap();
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
        axum::serve(listener, app).await.unwrap();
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
