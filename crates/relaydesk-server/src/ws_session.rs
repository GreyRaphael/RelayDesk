use crate::state::{PeerRole, ServerState, WaitingPeer};
use axum::{
    extract::{
        Path, Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::IntoResponse,
};
use futures_util::{SinkExt, StreamExt};
use relaydesk_proto::{FRAME_HEADER_LEN, MAX_FRAME_PAYLOAD, SessionChannel};
use serde::Deserialize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{oneshot, watch};
use tracing::{debug, info, warn};

const PAIR_TIMEOUT: Duration = Duration::from_secs(15);
const CANCEL_CLOSE_TIMEOUT: Duration = Duration::from_millis(200);
/// Exact max wire frame size (`FRAME_HEADER_LEN` + `MAX_FRAME_PAYLOAD` = 16 MiB + 5 B).
const WS_SESSION_MAX_MESSAGE_SIZE: usize = MAX_FRAME_PAYLOAD + FRAME_HEADER_LEN;

#[derive(Debug, Deserialize)]
pub struct SessionQuery {
    pub role: String,
    pub ch: SessionChannel,
    pub token: String,
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&c| c).await;
}

pub async fn ws_session_handler(
    ws: WebSocketUpgrade,
    Path(session_id): Path<String>,
    Query(query): Query<SessionQuery>,
    State(state): State<Arc<ServerState>>,
) -> Result<impl IntoResponse, (StatusCode, &'static str)> {
    let role = match query.role.as_str() {
        "host" => PeerRole::Host,
        "viewer" => PeerRole::Viewer,
        _ => return Err((StatusCode::BAD_REQUEST, "role must be 'host' or 'viewer'")),
    };

    let (owner, device_id) = {
        let now = Instant::now();
        let mut sessions = state.sessions.write().await;
        let Some(session) = sessions.get_mut(&session_id) else {
            return Err((StatusCode::NOT_FOUND, "session not found or expired"));
        };
        if session.is_expired(now) {
            sessions.remove(&session_id);
            return Err((StatusCode::NOT_FOUND, "session not found or expired"));
        }
        if !constant_time_eq(session.session_token.as_bytes(), query.token.as_bytes()) {
            return Err((StatusCode::UNAUTHORIZED, "invalid session token"));
        }
        if query.ch == SessionChannel::Video && !session.mode.uses_video() {
            return Err((
                StatusCode::BAD_REQUEST,
                "video channel disabled for this session mode",
            ));
        }
        let ch_state = session.channel_mut(query.ch);
        if ch_state.paired || !ch_state.claim_role(role) {
            return Err((
                StatusCode::CONFLICT,
                "session channel already paired or in use",
            ));
        }
        (session.owner.clone(), session.target_device_id.clone())
    };

    Ok(ws
        .max_message_size(WS_SESSION_MAX_MESSAGE_SIZE)
        .max_frame_size(WS_SESSION_MAX_MESSAGE_SIZE)
        .on_upgrade(move |socket| {
            handle_session_socket(socket, state, session_id, owner, device_id, role, query.ch)
        }))
}

struct BridgeRegistrationGuard {
    state: Arc<ServerState>,
    bridge_id: u64,
    counted_active: bool,
}

impl BridgeRegistrationGuard {
    fn mark_active(&mut self) {
        if !self.counted_active {
            self.state
                .active_relay_channels
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.counted_active = true;
        }
    }
}

impl Drop for BridgeRegistrationGuard {
    fn drop(&mut self) {
        self.state.unregister_active_bridge(self.bridge_id);
        if self.counted_active {
            self.state
                .active_relay_channels
                .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

async fn handle_session_socket(
    socket: WebSocket,
    state: Arc<ServerState>,
    session_id: String,
    owner: String,
    device_id: String,
    role: PeerRole,
    ch: SessionChannel,
) {
    // Register bridge cancellation handle BEFORE pairing so no kick/revocation can slip between
    // PendingSession removal and bridge startup.
    let (bridge_id, mut cancel_rx) = state.register_active_bridge(owner, device_id);
    let mut guard = BridgeRegistrationGuard {
        state: Arc::clone(&state),
        bridge_id,
        counted_active: false,
    };

    let partner_rx: Option<oneshot::Receiver<WebSocket>> = {
        let now = Instant::now();
        let mut sessions = state.sessions.write().await;
        let Some(session) = sessions.get_mut(&session_id) else {
            return;
        };
        if session.is_expired(now) {
            sessions.remove(&session_id);
            return;
        }
        let ch_state = session.channel_mut(ch);
        if ch_state.paired {
            return;
        }
        match ch_state.waiting.take() {
            Some(waiting) if waiting.role != role => {
                // Partner is already waiting — mark channel paired, evict session once both
                // channels are paired, and hand our socket over to the waiter's bridge task.
                ch_state.paired = true;
                if session.is_fully_paired() {
                    sessions.remove(&session_id);
                }
                drop(sessions);
                if waiting.partner_tx.send(socket).is_err() {
                    warn!(%session_id, ?ch, "partner dropped before handoff");
                }
                return;
            }
            Some(duplicate) => {
                // Same role reconnected; put it back and reject duplicate.
                ch_state.waiting = Some(duplicate);
                warn!(%session_id, ?role, ?ch, "duplicate role connection rejected");
                return;
            }
            None => {
                let (tx, rx) = oneshot::channel();
                ch_state.waiting = Some(WaitingPeer {
                    role,
                    partner_tx: tx,
                });
                Some(rx)
            }
        }
    };

    let Some(rx) = partner_rx else {
        return;
    };

    let partner_socket = tokio::select! {
        _ = wait_cancelled(&mut cancel_rx) => {
            info!(%session_id, ?role, ?ch, "waiting session cancelled");
            let mut sessions = state.sessions.write().await;
            if let Some(session) = sessions.get_mut(&session_id) {
                let ch_state = session.channel_mut(ch);
                if ch_state.waiting.as_ref().is_some_and(|w| w.role == role) {
                    ch_state.waiting = None;
                }
            }
            return;
        }
        res = tokio::time::timeout(PAIR_TIMEOUT, rx) => match res {
            Ok(Ok(partner)) => partner,
            _ => {
                warn!(%session_id, ?role, ?ch, "timed out waiting for peer on session channel");
                let mut sessions = state.sessions.write().await;
                if let Some(session) = sessions.get_mut(&session_id) {
                    let ch_state = session.channel_mut(ch);
                    if ch_state.waiting.as_ref().is_some_and(|w| w.role == role) {
                        ch_state.waiting = None;
                    }
                }
                return;
            }
        }
    };

    if *cancel_rx.borrow() {
        return;
    }

    let (host_ws, viewer_ws) = match role {
        PeerRole::Host => (socket, partner_socket),
        PeerRole::Viewer => (partner_socket, socket),
    };

    guard.mark_active();

    info!(%session_id, ?ch, "relay channel paired");
    // Forward both Ctrl and Video via backpressure-preserving pass-through (like RustDesk hbbr).
    // Deliberately avoid silent relay-side P-frame dropping ("dropping until IDR"): with a long
    // 60s GOP (1800 frames), silent drops hide congestion from the host (tx_drops=0) while
    // freezing the viewer at 0 kbps until the next natural IDR. Direct pass-through bounds relay
    // RAM to a single in-flight frame and propagates TCP backpressure straight back to the host's
    // `SendBackpressureThrottle`.
    bridge_passthrough(host_ws, viewer_ws, cancel_rx).await;
    debug!(%session_id, ?ch, "relay channel closed");
}

/// Low-latency, backpressure-preserving bidirectional WebSocket pass-through.
async fn bridge_passthrough(
    host_ws: WebSocket,
    viewer_ws: WebSocket,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let (mut h_tx, mut h_rx) = host_ws.split();
    let (mut v_tx, mut v_rx) = viewer_ws.split();

    let cancelled = {
        let h_to_v = async {
            while let Some(Ok(msg)) = h_rx.next().await {
                match msg {
                    Message::Binary(_) | Message::Text(_) => {
                        if v_tx.send(msg).await.is_err() {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        };

        let v_to_h = async {
            while let Some(Ok(msg)) = v_rx.next().await {
                match msg {
                    Message::Binary(_) | Message::Text(_) => {
                        if h_tx.send(msg).await.is_err() {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        };

        tokio::select! {
            _ = wait_cancelled(&mut cancel_rx) => true,
            _ = h_to_v => false,
            _ = v_to_h => false,
        }
    };

    if cancelled {
        let _ = tokio::time::timeout(CANCEL_CLOSE_TIMEOUT, async {
            let _ = h_tx.send(Message::Close(None)).await;
            let _ = v_tx.send(Message::Close(None)).await;
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::constant_time_eq;

    #[test]
    fn constant_time_eq_rejects_mismatched_tokens() {
        assert!(constant_time_eq(b"session-tok-123", b"session-tok-123"));
        assert!(!constant_time_eq(b"session-tok-123", b"session-tok-124"));
        assert!(!constant_time_eq(b"short", b"shorter"));
    }
}
