use crate::auth::{AdminUser, AuthUser, issue_token};
use crate::db::{VerifyOutcome, hash_password, validate_credentials, verify_user_record};
use crate::state::ServerState;
use axum::{
    Json,
    extract::{Path, State},
    http::{StatusCode, header},
    response::IntoResponse,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, atomic::Ordering};
use tracing::info;

const ADMIN_HTML: &str = include_str!("../admin/index.html");
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

pub async fn admin_page() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        ADMIN_HTML,
    )
}

#[derive(Debug, Serialize)]
pub struct AdminStatusResponse {
    pub initialized: bool,
    pub version: &'static str,
}

pub async fn status(
    State(state): State<Arc<ServerState>>,
) -> Result<Json<AdminStatusResponse>, (StatusCode, String)> {
    let db = Arc::clone(&state.db);
    let count = tokio::task::spawn_blocking(move || {
        let guard = db
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        guard.user_count()
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    Ok(Json(AdminStatusResponse {
        initialized: count > 0,
        version: SERVER_VERSION,
    }))
}

#[derive(Debug, Deserialize)]
pub struct BootstrapRequest {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Serialize)]
pub struct BootstrapResponse {
    pub token: String,
    pub username: String,
    pub is_admin: bool,
}

pub async fn bootstrap(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<BootstrapRequest>,
) -> Result<(StatusCode, Json<BootstrapResponse>), (StatusCode, String)> {
    let username = req.username.trim().to_string();
    let password = req.password;
    let db = Arc::clone(&state.db);

    let created = tokio::task::spawn_blocking(move || {
        validate_credentials(&username, &password)?;
        {
            let guard = db
                .lock()
                .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
            if guard.user_count()? > 0 {
                anyhow::bail!("server is already initialized");
            }
        }
        let hash = hash_password(&password)?;
        let mut guard = db
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        guard.bootstrap_first_admin_with_hash(&username, &hash)
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| {
        let msg = e.to_string();
        if msg.contains("already initialized") {
            (StatusCode::CONFLICT, msg)
        } else {
            (StatusCode::BAD_REQUEST, msg)
        }
    })?;

    let token = issue_token(&created.username, created.token_version, &state.jwt_secret)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    info!(admin = %created.username, "initialized first administrator via web bootstrap");
    Ok((
        StatusCode::CREATED,
        Json(BootstrapResponse {
            token,
            username: created.username,
            is_admin: true,
        }),
    ))
}

#[derive(Debug, Serialize)]
pub struct MeResponse {
    pub username: String,
    pub is_admin: bool,
    pub created_at: i64,
    pub version: &'static str,
}

pub async fn me(user: AuthUser) -> Json<MeResponse> {
    Json(MeResponse {
        username: user.username,
        is_admin: user.is_admin,
        created_at: user.created_at,
        version: SERVER_VERSION,
    })
}

#[derive(Debug, Deserialize)]
pub struct ChangeMyPasswordRequest {
    pub current_password: String,
    pub new_password: String,
}

#[derive(Debug, Serialize)]
pub struct ChangeMyPasswordResponse {
    pub token: String,
    pub username: String,
}

pub async fn change_my_password(
    State(state): State<Arc<ServerState>>,
    user: AuthUser,
    Json(req): Json<ChangeMyPasswordRequest>,
) -> Result<Json<ChangeMyPasswordResponse>, (StatusCode, String)> {
    let db = Arc::clone(&state.db);
    let username = user.username.clone();
    let cur = req.current_password;
    let next = req.new_password;

    let new_ver = tokio::task::spawn_blocking(move || -> Result<u64, (StatusCode, String)> {
        // Hold the DB mutex only for fast SQL reads/writes; run Argon2 verify & hash lock-free.
        let row = {
            let guard = db
                .lock()
                .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database lock poisoned".into()))?;
            guard
                .get_user_with_password_hash(&username)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        };
        let Some((stored_hash, rec)) = row else {
            return Err((StatusCode::UNAUTHORIZED, "current password is incorrect".into()));
        };
        match verify_user_record(&stored_hash, rec, &cur)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
        {
            VerifyOutcome::Ok(_) => {}
            VerifyOutcome::Disabled => {
                return Err((StatusCode::FORBIDDEN, "account is disabled".into()));
            }
            VerifyOutcome::InvalidCredentials => {
                return Err((StatusCode::UNAUTHORIZED, "current password is incorrect".into()));
            }
        }
        validate_credentials(&username, &next)
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
        let new_hash = hash_password(&next)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

        let guard = db
            .lock()
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database lock poisoned".into()))?;
        guard
            .update_password_hash(&username, &new_hash)
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))??;

    // Disconnect old agent connections using revoked credentials.
    state.kick_user(&user.username).await;

    let token = issue_token(&user.username, new_ver, &state.jwt_secret)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    info!(username = %user.username, "user changed own password");
    Ok(Json(ChangeMyPasswordResponse {
        token,
        username: user.username,
    }))
}

#[derive(Debug, Serialize)]
pub struct AdminOverviewResponse {
    pub version: &'static str,
    pub total_users: usize,
    pub admin_users: usize,
    pub disabled_users: usize,
    pub online_devices: usize,
    pub active_relay_channels: usize,
}

pub async fn overview(
    State(state): State<Arc<ServerState>>,
    _admin: AdminUser,
) -> Result<Json<AdminOverviewResponse>, (StatusCode, String)> {
    let db = Arc::clone(&state.db);
    let users = tokio::task::spawn_blocking(move || {
        let guard = db
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        guard.list_user_records()
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let total_users = users.len();
    let admin_users = users.iter().filter(|u| u.is_admin).count();
    let disabled_users = users.iter().filter(|u| u.disabled).count();
    let online_devices = state.agents.read().await.len();
    let active_relay_channels = state.active_relay_channels.load(Ordering::Relaxed);

    Ok(Json(AdminOverviewResponse {
        version: SERVER_VERSION,
        total_users,
        admin_users,
        disabled_users,
        online_devices,
        active_relay_channels,
    }))
}

#[derive(Debug, Serialize)]
pub struct AdminUserItem {
    pub username: String,
    pub is_admin: bool,
    pub disabled: bool,
    pub created_at: i64,
    pub online_devices: usize,
}

#[derive(Debug, Serialize)]
pub struct AdminUserListResponse {
    pub users: Vec<AdminUserItem>,
}

pub async fn list_users(
    State(state): State<Arc<ServerState>>,
    _admin: AdminUser,
) -> Result<Json<AdminUserListResponse>, (StatusCode, String)> {
    let db = Arc::clone(&state.db);
    let records = tokio::task::spawn_blocking(move || {
        let guard = db
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        guard.list_user_records()
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let mut online_by_user: HashMap<String, usize> = HashMap::new();
    {
        let agents = state.agents.read().await;
        for (owner, _) in agents.keys() {
            *online_by_user.entry(owner.clone()).or_insert(0) += 1;
        }
    }

    let users = records
        .into_iter()
        .map(|u| {
            let online_devices = online_by_user.get(&u.username).copied().unwrap_or(0);
            AdminUserItem {
                username: u.username,
                is_admin: u.is_admin,
                disabled: u.disabled,
                created_at: u.created_at,
                online_devices,
            }
        })
        .collect();

    Ok(Json(AdminUserListResponse { users }))
}

#[derive(Debug, Deserialize)]
pub struct CreateUserRequest {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub is_admin: bool,
}

pub async fn create_user(
    State(state): State<Arc<ServerState>>,
    admin: AdminUser,
    Json(req): Json<CreateUserRequest>,
) -> Result<(StatusCode, Json<AdminUserItem>), (StatusCode, String)> {
    let username = req.username.trim().to_string();
    let password = req.password;
    let is_admin = req.is_admin;
    let db = Arc::clone(&state.db);

    let rec = tokio::task::spawn_blocking(move || {
        validate_credentials(&username, &password)?;
        let hash = hash_password(&password)?;
        let guard = db
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        guard.create_user_with_hash(&username, &hash, is_admin)?;
        guard
            .get_user(&username)?
            .ok_or_else(|| anyhow::anyhow!("failed to reload created user"))
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(|e| {
        let msg = e.to_string();
        if msg.contains("already exists") {
            (StatusCode::CONFLICT, msg)
        } else {
            (StatusCode::BAD_REQUEST, msg)
        }
    })?;

    info!(actor = %admin.username, target = %rec.username, is_admin = rec.is_admin, "admin created user");
    Ok((
        StatusCode::CREATED,
        Json(AdminUserItem {
            username: rec.username,
            is_admin: rec.is_admin,
            disabled: rec.disabled,
            created_at: rec.created_at,
            online_devices: 0,
        }),
    ))
}

#[derive(Debug, Deserialize)]
pub struct ResetPasswordRequest {
    pub password: String,
}

#[derive(Debug, Serialize)]
pub struct ResetPasswordResponse {
    pub username: String,
    pub kicked_devices: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_token: Option<String>,
}

pub async fn reset_password(
    State(state): State<Arc<ServerState>>,
    admin: AdminUser,
    Path(username): Path<String>,
    Json(req): Json<ResetPasswordRequest>,
) -> Result<Json<ResetPasswordResponse>, (StatusCode, String)> {
    let db = Arc::clone(&state.db);
    let target = username.clone();
    let password = req.password;

    let new_ver = tokio::task::spawn_blocking(move || {
        validate_credentials(&target, &password)?;
        let hash = hash_password(&password)?;
        let guard = db
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        guard.update_password_hash(&target, &hash)
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(map_user_mutation_error)?;

    let kicked_devices = state.kick_user(&username).await;
    // If the admin reset their own password, issue a fresh token so the web session stays active.
    let new_token = if admin.username == username {
        Some(
            issue_token(&username, new_ver, &state.jwt_secret)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?,
        )
    } else {
        None
    };

    info!(actor = %admin.username, target = %username, kicked_devices, "admin reset password");
    Ok(Json(ResetPasswordResponse {
        username,
        kicked_devices,
        new_token,
    }))
}

#[derive(Debug, Deserialize)]
pub struct SetStatusRequest {
    pub disabled: bool,
}

#[derive(Debug, Serialize)]
pub struct StatusUpdateResponse {
    pub username: String,
    pub disabled: bool,
    pub kicked_devices: usize,
}

pub async fn set_status(
    State(state): State<Arc<ServerState>>,
    admin: AdminUser,
    Path(username): Path<String>,
    Json(req): Json<SetStatusRequest>,
) -> Result<Json<StatusUpdateResponse>, (StatusCode, String)> {
    let db = Arc::clone(&state.db);
    let target = username.clone();
    let disabled = req.disabled;

    let updated = tokio::task::spawn_blocking(move || {
        let mut guard = db
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        guard.set_user_disabled(&target, disabled)
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(map_user_mutation_error)?;

    let kicked_devices = if updated.disabled {
        state.kick_user(&username).await
    } else {
        0
    };

    info!(actor = %admin.username, target = %username, disabled = updated.disabled, kicked_devices, "admin updated user status");
    Ok(Json(StatusUpdateResponse {
        username: updated.username,
        disabled: updated.disabled,
        kicked_devices,
    }))
}

#[derive(Debug, Deserialize)]
pub struct SetRoleRequest {
    pub is_admin: bool,
}

#[derive(Debug, Serialize)]
pub struct RoleUpdateResponse {
    pub username: String,
    pub is_admin: bool,
}

pub async fn set_role(
    State(state): State<Arc<ServerState>>,
    admin: AdminUser,
    Path(username): Path<String>,
    Json(req): Json<SetRoleRequest>,
) -> Result<Json<RoleUpdateResponse>, (StatusCode, String)> {
    let db = Arc::clone(&state.db);
    let target = username.clone();
    let is_admin = req.is_admin;

    let updated = tokio::task::spawn_blocking(move || {
        let mut guard = db
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        guard.set_user_admin(&target, is_admin)
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(map_user_mutation_error)?;

    info!(actor = %admin.username, target = %username, is_admin = updated.is_admin, "admin updated user role");
    Ok(Json(RoleUpdateResponse {
        username: updated.username,
        is_admin: updated.is_admin,
    }))
}

#[derive(Debug, Serialize)]
pub struct DeleteUserResponse {
    pub username: String,
    pub kicked_devices: usize,
}

pub async fn delete_user(
    State(state): State<Arc<ServerState>>,
    admin: AdminUser,
    Path(username): Path<String>,
) -> Result<Json<DeleteUserResponse>, (StatusCode, String)> {
    let db = Arc::clone(&state.db);
    let target = username.clone();

    let deleted = tokio::task::spawn_blocking(move || {
        let mut guard = db
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        guard.delete_user(&target)
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
    .map_err(map_user_mutation_error)?;

    if !deleted {
        return Err((StatusCode::NOT_FOUND, format!("user '{username}' not found")));
    }

    let kicked_devices = state.kick_user(&username).await;
    info!(actor = %admin.username, target = %username, kicked_devices, "admin deleted user");
    Ok(Json(DeleteUserResponse {
        username,
        kicked_devices,
    }))
}

#[derive(Debug, Serialize)]
pub struct OnlineDeviceItem {
    pub owner: String,
    pub device_id: String,
    pub name: String,
    pub os: String,
    pub lan_addrs: Vec<String>,
    pub direct_port: Option<u16>,
    pub last_seen_ms: u64,
}

#[derive(Debug, Serialize)]
pub struct OnlineDeviceListResponse {
    pub devices: Vec<OnlineDeviceItem>,
}

pub async fn list_online_devices(
    State(state): State<Arc<ServerState>>,
    _admin: AdminUser,
) -> Json<OnlineDeviceListResponse> {
    let agents = state.agents.read().await;
    let mut devices: Vec<OnlineDeviceItem> = agents
        .iter()
        .map(|((owner, _), agent)| OnlineDeviceItem {
            owner: owner.clone(),
            device_id: agent.info.device_id.clone(),
            name: agent.info.name.clone(),
            os: agent.info.os.clone(),
            lan_addrs: agent.info.lan_addrs.clone(),
            direct_port: agent.info.direct_port,
            last_seen_ms: agent.info.last_seen_ms,
        })
        .collect();
    devices.sort_by(|a, b| a.owner.cmp(&b.owner).then_with(|| a.name.cmp(&b.name)));
    Json(OnlineDeviceListResponse { devices })
}

pub async fn kick_device(
    State(state): State<Arc<ServerState>>,
    admin: AdminUser,
    Path((username, device_id)): Path<(String, String)>,
) -> Result<StatusCode, (StatusCode, String)> {
    if state.kick_device(&username, &device_id).await {
        info!(actor = %admin.username, %username, %device_id, "admin kicked online device");
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err((StatusCode::NOT_FOUND, "device is not online".into()))
    }
}

fn map_user_mutation_error(err: anyhow::Error) -> (StatusCode, String) {
    let msg = err.to_string();
    if msg.contains("does not exist") {
        (StatusCode::NOT_FOUND, msg)
    } else if msg.contains("last active administrator") {
        (StatusCode::CONFLICT, msg)
    } else {
        (StatusCode::BAD_REQUEST, msg)
    }
}
