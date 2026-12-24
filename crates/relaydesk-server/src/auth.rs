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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,
    pub exp: u64,
}

pub fn issue_token(username: &str, secret: &[u8]) -> Result<String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let claims = Claims {
        sub: username.to_string(),
        exp: now + TOKEN_TTL_SECS,
    };
    let key = EncodingKey::from_secret(secret)?;
    let token = encode(&Header::new(Algorithm::HS256), &claims, &key)?;
    Ok(token)
}

pub fn verify_token(token: &str, secret: &[u8]) -> Result<String> {
    let validation = Validation::new(Algorithm::HS256);
    let key = DecodingKey::from_secret(secret)?;
    let data = decode::<Claims>(token, &key, &validation)?;
    Ok(data.claims.sub)
}

/// Authenticated user extracted from `Authorization: Bearer <jwt>` or `?token=<jwt>`.
#[derive(Debug, Clone)]
pub struct AuthUser {
    pub username: String,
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

        match verify_token(&token, &state.jwt_secret) {
            Ok(username) => Ok(AuthUser { username }),
            Err(_) => Err((StatusCode::UNAUTHORIZED, "invalid or expired token")),
        }
    }
}
