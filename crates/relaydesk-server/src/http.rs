use crate::auth::{AuthUser, issue_token};
use crate::db::VerifyOutcome;
use crate::state::{PendingSession, ServerState};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use relaydesk_proto::{
    CreateSessionRequest, CreateSessionResponse, DeviceListResponse, LoginRequest, LoginResponse,
    ServerToAgent,
};
use std::sync::Arc;
use std::time::Instant;
use uuid::Uuid;

pub async fn healthz() -> &'static str {
    "ok"
}

pub fn client_ip_from_headers(headers: &HeaderMap) -> String {
    if let Some(ip) = headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return ip.to_string();
    }
    if let Some(xff) = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return xff.to_string();
    }
    "direct".to_string()
}

pub async fn login(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<LoginRequest>,
) -> Result<Json<LoginResponse>, (StatusCode, String)> {
    let client_ip = client_ip_from_headers(&headers);
    let username = req.username.trim().to_string();

    {
        let mut limiter = state
            .login_limiter
            .lock()
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "limiter lock poisoned".into()))?;
        if limiter.is_limited(&client_ip, &username) {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                "too many failed login attempts, please try again later".into(),
            ));
        }
    }

    let db = Arc::clone(&state.db);
    let user_for_db = username.clone();
    let password = req.password;

    let outcome = tokio::task::spawn_blocking(move || {
        let guard = db
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        guard.verify_user(&user_for_db, &password)
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let user = match outcome {
        VerifyOutcome::Ok(u) => {
            if let Ok(mut limiter) = state.login_limiter.lock() {
                limiter.record_success(&client_ip, &username);
            }
            u
        }
        VerifyOutcome::Disabled => {
            if let Ok(mut limiter) = state.login_limiter.lock() {
                limiter.record_failure(&client_ip, &username);
            }
            return Err((StatusCode::FORBIDDEN, "account is disabled".into()));
        }
        VerifyOutcome::InvalidCredentials => {
            if let Ok(mut limiter) = state.login_limiter.lock() {
                limiter.record_failure(&client_ip, &username);
            }
            return Err((
                StatusCode::UNAUTHORIZED,
                "invalid username or password".into(),
            ));
        }
    };

    let token = issue_token(&user.username, user.token_version, &state.jwt_secret)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(Json(LoginResponse {
        token,
        username: user.username,
    }))
}

pub async fn list_devices(
    State(state): State<Arc<ServerState>>,
    user: AuthUser,
) -> Json<DeviceListResponse> {
    let agents = state.agents.read().await;
    let mut devices: Vec<_> = agents
        .iter()
        .filter(|((owner, _), _)| owner == &user.username)
        .map(|(_, agent)| agent.info.clone())
        .collect();
    devices.sort_by(|a, b| a.name.cmp(&b.name));
    Json(DeviceListResponse { devices })
}

pub async fn create_session(
    State(state): State<Arc<ServerState>>,
    user: AuthUser,
    Json(req): Json<CreateSessionRequest>,
) -> Result<Json<CreateSessionResponse>, (StatusCode, String)> {
    state.sweep_expired_sessions().await;

    let (target_lan_addrs, target_direct_port, agent_tx) = {
        let agents = state.agents.read().await;
        let Some(agent) = agents.get(&(user.username.clone(), req.target_device_id.clone())) else {
            return Err((StatusCode::NOT_FOUND, "target device is offline".into()));
        };
        (
            agent.info.lan_addrs.clone(),
            agent.info.direct_port,
            agent.tx.clone(),
        )
    };

    let session_id = Uuid::new_v4().simple().to_string();
    let session_token = format!(
        "{}{}",
        Uuid::new_v4().simple(),
        Uuid::new_v4().simple()
    );

    {
        let mut sessions = state.sessions.write().await;
        sessions.insert(
            session_id.clone(),
            PendingSession {
                owner: user.username.clone(),
                session_token: session_token.clone(),
                created_at: Instant::now(),
                video: None,
                ctrl: None,
            },
        );
    }

    let invite = ServerToAgent::SessionInvite {
        session_id: session_id.clone(),
        session_token: session_token.clone(),
        viewer_name: user.username,
    };

    if agent_tx.send(invite).await.is_err() {
        state.sessions.write().await.remove(&session_id);
        return Err((StatusCode::GONE, "target device disconnected".into()));
    }

    Ok(Json(CreateSessionResponse {
        session_id,
        session_token,
        target_lan_addrs,
        target_direct_port,
    }))
}
