use crate::auth::{AuthUser, issue_token};
use crate::db::{VerifyOutcome, verify_user_record};
use crate::state::{ChannelState, PendingSession, ServerState};
use axum::{
    Json,
    extract::{ConnectInfo, FromRequestParts, State},
    http::{HeaderMap, StatusCode, request::Parts},
};
use relaydesk_proto::{
    CreateSessionRequest, CreateSessionResponse, DeviceListResponse, LoginRequest, LoginResponse,
    ServerToAgent,
};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;
use uuid::Uuid;

pub async fn healthz() -> &'static str {
    "ok"
}

/// Optional peer [`SocketAddr`] extractor backed by [`ConnectInfo<SocketAddr>`] request extensions.
/// Works seamlessly across `into_make_service_with_connect_info`, native TLS (`serve_tls`), and
/// bare `Router` test servers without panicking when `ConnectInfo` is absent.
pub struct MaybeConnectInfo(pub Option<SocketAddr>);

impl<S: Send + Sync> FromRequestParts<S> for MaybeConnectInfo {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let addr = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0);
        Ok(Self(addr))
    }
}

fn parse_header_ip(raw: &str) -> Option<IpAddr> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    trimmed
        .parse::<IpAddr>()
        .ok()
        .or_else(|| trimmed.parse::<SocketAddr>().ok().map(|sa| sa.ip()))
        .map(|ip| ip.to_canonical())
}

/// Resolve the canonical client [`IpAddr`] from direct peer info and trusted reverse-proxy headers.
///
/// Only trusts `X-Real-IP` / `X-Forwarded-For` when `trust_proxy == true` OR the direct TCP peer
/// is a loopback address (so local reverse proxies like Caddy work automatically while direct TLS
/// deployments cannot be spoofed or globally locked out under a shared `"direct"` bucket).
pub fn resolve_client_ip_addr(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    trust_proxy: bool,
) -> Option<IpAddr> {
    let peer_ip = peer.map(|addr| addr.ip().to_canonical());
    let allow_proxy_headers = trust_proxy || peer_ip.is_some_and(|ip| ip.is_loopback());

    if allow_proxy_headers {
        if let Some(ip) = headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_header_ip)
        {
            return Some(ip);
        }
        if let Some(ip) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next())
            .and_then(parse_header_ip)
        {
            return Some(ip);
        }
    }

    peer_ip
}

/// Resolve the client IP string used for login rate limiting.
pub fn resolve_client_ip(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    trust_proxy: bool,
) -> String {
    resolve_client_ip_addr(headers, peer, trust_proxy)
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "direct".to_string())
}

fn is_local_or_private_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local()
        }
    }
}

/// Decide whether the viewer and host may share a direct LAN path based on their observed
/// server-facing IPs. When both sides have distinct public IPs (e.g. mobile 4G/5G or home Wi-Fi
/// reaching an office host via VPS), omitting unreachable RFC1918 LAN hints lets the viewer dial
/// WSS immediately with zero `LAN_HEAD_START` delay.
pub(crate) fn should_advertise_lan_addrs(
    viewer_ip: Option<IpAddr>,
    host_ip: Option<IpAddr>,
) -> bool {
    match (viewer_ip, host_ip) {
        (Some(v), Some(h)) => {
            let v = v.to_canonical();
            let h = h.to_canonical();
            if v == h {
                return true;
            }
            // Two devices on the same IPv6 LAN share a /64 prefix even with distinct SLAAC IDs.
            if let (IpAddr::V6(va), IpAddr::V6(hb)) = (v, h)
                && va.octets()[..8] == hb.octets()[..8]
            {
                return true;
            }
            // Self-hosted LAN VPS or local test setups where both peers arrive from private IPs.
            is_local_or_private_ip(v) && is_local_or_private_ip(h)
        }
        // When peer IP is unavailable (e.g. bare test router), fall back to client subnet checks.
        _ => true,
    }
}

pub async fn login(
    State(state): State<Arc<ServerState>>,
    MaybeConnectInfo(peer): MaybeConnectInfo,
    headers: HeaderMap,
    Json(req): Json<LoginRequest>,
) -> Result<Json<LoginResponse>, (StatusCode, String)> {
    let client_ip = resolve_client_ip(&headers, peer, state.trust_proxy);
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

    let outcome = tokio::task::spawn_blocking(move || -> anyhow::Result<VerifyOutcome> {
        // Hold the SQLite mutex only for the fast primary-key lookup; run Argon2 lock-free.
        let row = {
            let guard = db
                .lock()
                .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
            guard.get_user_with_password_hash(&user_for_db)?
        };
        match row {
            Some((stored_hash, rec)) => verify_user_record(&stored_hash, rec, &password),
            None => Ok(VerifyOutcome::InvalidCredentials),
        }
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
    MaybeConnectInfo(peer): MaybeConnectInfo,
    headers: HeaderMap,
    user: AuthUser,
    Json(req): Json<CreateSessionRequest>,
) -> Result<Json<CreateSessionResponse>, (StatusCode, String)> {
    state.sweep_expired_sessions().await;
    let viewer_ip = resolve_client_ip_addr(&headers, peer, state.trust_proxy);

    let (target_lan_addrs, target_direct_port, agent_tx) = {
        let agents = state.agents.read().await;
        let Some(agent) = agents.get(&(user.username.clone(), req.target_device_id.clone())) else {
            return Err((StatusCode::NOT_FOUND, "target device is offline".into()));
        };
        let advertise_lan = should_advertise_lan_addrs(viewer_ip, agent.client_ip);
        let (lan_addrs, direct_port) = if advertise_lan {
            (agent.info.lan_addrs.clone(), agent.info.direct_port)
        } else {
            (Vec::new(), None)
        };
        (lan_addrs, direct_port, agent.tx.clone())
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
                target_device_id: req.target_device_id,
                session_token: session_token.clone(),
                mode: req.mode,
                created_at: Instant::now(),
                video: ChannelState::default(),
                ctrl: ChannelState::default(),
            },
        );
    }

    let invite = ServerToAgent::SessionInvite {
        session_id: session_id.clone(),
        session_token: session_token.clone(),
        viewer_name: user.username,
        viewer_codecs: req.supported_codecs,
        mode: req.mode,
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
        mode: req.mode,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn direct_non_loopback_peer_ignores_spoofed_proxy_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", HeaderValue::from_static("1.2.3.4"));
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("5.6.7.8, 9.10.11.12"),
        );

        let peer_a: SocketAddr = "198.51.100.10:50001".parse().unwrap();
        let peer_b: SocketAddr = "198.51.100.20:50002".parse().unwrap();
        assert_eq!(resolve_client_ip(&headers, Some(peer_a), false), "198.51.100.10");
        assert_eq!(resolve_client_ip(&headers, Some(peer_b), false), "198.51.100.20");
    }

    #[test]
    fn loopback_peer_automatically_trusts_proxy_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", HeaderValue::from_static("203.0.113.9"));

        let v4_loopback: SocketAddr = "127.0.0.1:43210".parse().unwrap();
        let v6_loopback: SocketAddr = "[::1]:43210".parse().unwrap();
        let v4_mapped: SocketAddr = "[::ffff:127.0.0.1]:43210".parse().unwrap();
        assert_eq!(resolve_client_ip(&headers, Some(v4_loopback), false), "203.0.113.9");
        assert_eq!(resolve_client_ip(&headers, Some(v6_loopback), false), "203.0.113.9");
        assert_eq!(resolve_client_ip(&headers, Some(v4_mapped), false), "203.0.113.9");

        // Without proxy headers, loopback resolves to the real loopback IP (never shared "direct").
        let empty = HeaderMap::new();
        assert_eq!(resolve_client_ip(&empty, Some(v4_loopback), false), "127.0.0.1");
    }

    #[test]
    fn trust_proxy_flag_enables_proxy_headers_from_non_loopback_proxies() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.42, 10.0.0.5"),
        );
        let remote_proxy: SocketAddr = "10.0.0.5:39120".parse().unwrap();
        assert_eq!(resolve_client_ip(&headers, Some(remote_proxy), false), "10.0.0.5");
        assert_eq!(resolve_client_ip(&headers, Some(remote_proxy), true), "203.0.113.42");
    }

    #[test]
    fn advertise_lan_addrs_only_when_peers_share_public_network_or_private_lan() {
        let pub_a: IpAddr = "198.51.100.10".parse().unwrap();
        let pub_b: IpAddr = "203.0.113.20".parse().unwrap();
        let cgnat_a: IpAddr = "100.64.1.10".parse().unwrap();
        let cgnat_b: IpAddr = "100.64.2.20".parse().unwrap();
        let lan_a: IpAddr = "192.168.1.10".parse().unwrap();
        let lan_b: IpAddr = "192.168.1.50".parse().unwrap();
        let v6_a: IpAddr = "2001:db8:abcd:1234::10".parse().unwrap();
        let v6_same_lan: IpAddr = "2001:db8:abcd:1234::99".parse().unwrap();
        let v6_other_net: IpAddr = "2001:db8:abcd:9999::10".parse().unwrap();

        // Same public NAT IP or same IPv6 /64 -> advertise LAN direct hints.
        assert!(should_advertise_lan_addrs(Some(pub_a), Some(pub_a)));
        assert!(should_advertise_lan_addrs(Some(v6_a), Some(v6_same_lan)));
        // Self-hosted LAN server (both private) or missing peer IP -> advertise LAN hints.
        assert!(should_advertise_lan_addrs(Some(lan_a), Some(lan_b)));
        assert!(should_advertise_lan_addrs(None, Some(pub_a)));

        // Distinct public networks (or carrier CGNAT / mixed v4-v6) -> skip LAN head-start.
        assert!(!should_advertise_lan_addrs(Some(pub_a), Some(pub_b)));
        assert!(!should_advertise_lan_addrs(Some(v6_a), Some(v6_other_net)));
        assert!(!should_advertise_lan_addrs(Some(pub_a), Some(v6_a)));
        assert!(!should_advertise_lan_addrs(Some(cgnat_a), Some(cgnat_b)));
        assert!(!should_advertise_lan_addrs(Some(lan_a), Some(pub_b)));
    }
}
