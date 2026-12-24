use crate::auth::{AuthUser, issue_token};
use crate::state::{PendingSession, ServerState};
use axum::{
    Json,
    extract::State,
    http::StatusCode,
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

pub async fn login(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<LoginRequest>,
) -> Result<Json<LoginResponse>, (StatusCode, String)> {
    let db = Arc::clone(&state.db);
    let username = req.username.clone();
    let password = req.password;

    let valid = tokio::task::spawn_blocking(move || {
        let guard = db
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        guard.verify_user(&username, &password)
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    if !valid {
        return Err((StatusCode::UNAUTHORIZED, "invalid username or password".into()));
    }

    let token = issue_token(&req.username, &state.jwt_secret)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(Json(LoginResponse {
        token,
        username: req.username,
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
    let session_token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());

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
