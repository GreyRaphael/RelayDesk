use crate::state::ServerState;
use anyhow::Result;
use axum::{
    extract::FromRequestParts,
    http::{StatusCode, header, request::Parts},
};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const TOKEN_TTL_SECS: u64 = 30 * 24 * 3600; // 30 days

fn default_token_version() -> u64 {
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub exp: u64,
    #[serde(default = "default_token_version")]
    pub ver: u64,
}

pub fn issue_token(username: &str, token_version: u64, secret: &[u8]) -> Result<String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let claims = Claims {
        sub: username.to_string(),
        exp: now + TOKEN_TTL_SECS,
        ver: token_version,
    };
    let key = EncodingKey::from_secret(secret)?;
    let token = encode(&Header::new(Algorithm::HS256), &claims, &key)?;
    Ok(token)
}

pub fn verify_token(token: &str, secret: &[u8]) -> Result<Claims> {
    let validation = Validation::new(Algorithm::HS256);
    let key = DecodingKey::from_secret(secret)?;
    let data = decode::<Claims>(token, &key, &validation)?;
    Ok(data.claims)
}

/// Authenticated active user verified against both JWT signature and live SQLite `token_version` / `disabled`.
#[derive(Debug, Clone)]
pub struct AuthUser {
    pub username: String,
    pub is_admin: bool,
    pub created_at: i64,
}

impl FromRequestParts<Arc<ServerState>> for AuthUser {
    type Rejection = (StatusCode, &'static str);

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<ServerState>,
    ) -> std::result::Result<Self, Self::Rejection> {
        let bearer = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.strip_prefix("Bearer "))
            .map(str::to_owned);

        let token = bearer.or_else(|| {
            parts.uri.query().and_then(|q| {
                q.split('&').find_map(|pair| {
                    let (k, v) = pair.split_once('=')?;
                    (k == "token").then(|| v.to_owned())
                })
            })
        });

        let Some(token) = token else {
            return Err((StatusCode::UNAUTHORIZED, "missing bearer token"));
        };

        let claims = verify_token(&token, &state.jwt_secret)
            .map_err(|_| (StatusCode::UNAUTHORIZED, "invalid or expired token"))?;

        let db = Arc::clone(&state.db);
        let username = claims.sub;
        let user = tokio::task::spawn_blocking(move || {
            let guard = db
                .lock()
                .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database lock poisoned"))?;
            guard
                .get_user(&username)
                .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "database error"))
        })
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "auth task failed"))??;

        let Some(user) = user else {
            return Err((StatusCode::UNAUTHORIZED, "user no longer exists"));
        };
        if user.disabled {
            return Err((StatusCode::FORBIDDEN, "account is disabled"));
        }
        if user.token_version != claims.ver {
            return Err((StatusCode::UNAUTHORIZED, "token revoked"));
        }

        Ok(AuthUser {
            username: user.username,
            is_admin: user.is_admin,
            created_at: user.created_at,
        })
    }
}

/// Authenticated administrator user required for all `/api/admin/*` management routes.
#[derive(Debug, Clone)]
pub struct AdminUser {
    pub username: String,
}

impl FromRequestParts<Arc<ServerState>> for AdminUser {
    type Rejection = (StatusCode, &'static str);

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<ServerState>,
    ) -> std::result::Result<Self, Self::Rejection> {
        let user = AuthUser::from_request_parts(parts, state).await?;
        if !user.is_admin {
            return Err((StatusCode::FORBIDDEN, "administrator privileges required"));
        }
        Ok(AdminUser {
            username: user.username,
        })
    }
}
