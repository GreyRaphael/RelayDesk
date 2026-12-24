use crate::state::{PeerRole, ServerState, WaitingPeer};
use axum::{
    extract::{
        Path, Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::IntoResponse,
};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use relaydesk_proto::SessionChannel;
use serde::Deserialize;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, oneshot};
use tracing::{debug, info, warn};

const PAIR_TIMEOUT: Duration = Duration::from_secs(15);
/// Max queued video frames per direction when the viewer falls behind.
/// Stale frames are evicted instead of accumulating latency or OOMing the relay.
const VIDEO_QUEUE_CAP: usize = 8;

#[derive(Debug, Deserialize)]
pub struct SessionQuery {
    pub role: String,
    pub ch: SessionChannel,
    pub token: String,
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

    {
        let sessions = state.sessions.read().await;
        let Some(session) = sessions.get(&session_id) else {
            return Err((StatusCode::NOT_FOUND, "session not found or expired"));
        };
        if session.session_token != query.token {
            return Err((StatusCode::UNAUTHORIZED, "invalid session token"));
        }
    }

    Ok(ws.on_upgrade(move |socket| {
        handle_session_socket(socket, state, session_id, role, query.ch)
    }))
}

async fn handle_session_socket(
    socket: WebSocket,
    state: Arc<ServerState>,
    session_id: String,
    role: PeerRole,
    ch: SessionChannel,
) {
    let partner_rx: Option<oneshot::Receiver<WebSocket>> = {
        let mut sessions = state.sessions.write().await;
        let Some(session) = sessions.get_mut(&session_id) else {
            return;
        };
        let slot = ServerState::channel_slot(session, ch);
        match slot.take() {
            Some(waiting) if waiting.role != role => {
                // Partner is already waiting — hand over our socket so the waiter drives the bridge.
                if waiting.partner_tx.send(socket).is_err() {
                    warn!(%session_id, ?ch, "partner dropped before handoff");
                }
                return;
            }
            Some(duplicate) => {
                // Same role reconnected; put it back and reject duplicate.
                *slot = Some(duplicate);
                warn!(%session_id, ?role, ?ch, "duplicate role connection rejected");
                return;
            }
            None => {
                let (tx, rx) = oneshot::channel();
                *slot = Some(WaitingPeer {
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

    let partner_socket = match tokio::time::timeout(PAIR_TIMEOUT, rx).await {
        Ok(Ok(partner)) => partner,
        _ => {
            warn!(%session_id, ?role, ?ch, "timed out waiting for peer on session channel");
            let mut sessions = state.sessions.write().await;
            if let Some(session) = sessions.get_mut(&session_id) {
                let slot = ServerState::channel_slot(session, ch);
                if slot.as_ref().is_some_and(|w| w.role == role) {
                    *slot = None;
                }
            }
            return;
        }
    };

    let (host_ws, viewer_ws) = match role {
        PeerRole::Host => (socket, partner_socket),
        PeerRole::Viewer => (partner_socket, socket),
    };

    info!(%session_id, ?ch, "relay channel paired");
    match ch {
        SessionChannel::Ctrl => bridge_reliable(host_ws, viewer_ws).await,
        SessionChannel::Video => bridge_video_drop_stale(host_ws, viewer_ws).await,
    }
    debug!(%session_id, ?ch, "relay channel closed");
}

/// Low-latency bidirectional forwarding for control messages (mouse, keyboard, clipboard).
async fn bridge_reliable(host_ws: WebSocket, viewer_ws: WebSocket) {
    let (mut h_tx, mut h_rx) = host_ws.split();
    let (mut v_tx, mut v_rx) = viewer_ws.split();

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
        _ = h_to_v => {},
        _ = v_to_h => {},
    }
}

/// Bounded drop-oldest forwarding for the video channel.
/// Protects VPS RAM and keeps latency low when a viewer has slow downlink bandwidth.
async fn bridge_video_drop_stale(host_ws: WebSocket, viewer_ws: WebSocket) {
    let (mut h_tx, mut h_rx) = host_ws.split();
    let (mut v_tx, mut v_rx) = viewer_ws.split();

    let queue = Arc::new(Mutex::new(VecDeque::<Bytes>::with_capacity(VIDEO_QUEUE_CAP)));
    let notify = Arc::new(Notify::new());
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let q_in = Arc::clone(&queue);
    let n_in = Arc::clone(&notify);
    let c_in = Arc::clone(&closed);

    let host_reader = async move {
        while let Some(Ok(msg)) = h_rx.next().await {
            match msg {
                Message::Binary(data) => {
                    if let Ok(mut guard) = q_in.lock() {
                        if guard.len() >= VIDEO_QUEUE_CAP {
                            guard.pop_front();
                        }
                        guard.push_back(data);
                    }
                    n_in.notify_one();
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
        c_in.store(true, std::sync::atomic::Ordering::Release);
        n_in.notify_one();
    };

    let q_out = Arc::clone(&queue);
    let n_out = Arc::clone(&notify);
    let c_out = Arc::clone(&closed);

    let viewer_writer = async move {
        loop {
            let next_frame = {
                q_out
                    .lock()
                    .ok()
                    .and_then(|mut guard| guard.pop_front())
            };
            if let Some(frame) = next_frame {
                if v_tx.send(Message::Binary(frame)).await.is_err() {
                    break;
                }
                continue;
            }
            if c_out.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            n_out.notified().await;
        }
    };

    // Viewer -> Host on the video channel is normally idle, just observe close/reverse packets.
    let viewer_reader = async move {
        while let Some(Ok(msg)) = v_rx.next().await {
            match msg {
                Message::Binary(data) => {
                    if h_tx.send(Message::Binary(data)).await.is_err() {
                        break;
                    }
                }
                Message::Close(_) => break,
                _ => {}
            }
        }
    };

    tokio::select! {
        _ = async { tokio::join!(host_reader, viewer_writer) } => {},
        _ = viewer_reader => {},
    }
}
