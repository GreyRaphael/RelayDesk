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
use relaydesk_proto::{FRAME_HEADER_LEN, MAX_FRAME_PAYLOAD, SessionChannel};
use serde::Deserialize;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, oneshot, watch};
use tracing::{debug, info, warn};

const PAIR_TIMEOUT: Duration = Duration::from_secs(15);
const CANCEL_CLOSE_TIMEOUT: Duration = Duration::from_millis(200);
/// Exact max wire frame size (`FRAME_HEADER_LEN` + `MAX_FRAME_PAYLOAD` = 16 MiB + 5 B).
const WS_SESSION_MAX_MESSAGE_SIZE: usize = MAX_FRAME_PAYLOAD + FRAME_HEADER_LEN;
/// Max queued video frames per direction when the viewer falls behind.
/// Stale frames are evicted instead of accumulating latency or OOMing the relay.
const VIDEO_QUEUE_CAP: usize = 8;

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
    match ch {
        SessionChannel::Ctrl => bridge_reliable(host_ws, viewer_ws, cancel_rx).await,
        SessionChannel::Video => bridge_video_drop_stale(host_ws, viewer_ws, cancel_rx).await,
    }
    debug!(%session_id, ?ch, "relay channel closed");
}

/// Low-latency bidirectional forwarding for control messages (mouse, keyboard, clipboard).
async fn bridge_reliable(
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

/// Bounded H.264 IDR-aware video relay queue.
/// - When a fresh IDR keyframe arrives while the queue is backed up (or after drops), evicts all
///   stale frames so the viewer jumps straight to the newest clean keyframe with minimal latency.
/// - Once a P-frame is dropped due to overflow, suppresses subsequent broken P-frames until the
///   next IDR arrives, avoiding macroblock corruption and wasted WAN bandwidth.
struct VideoRelayQueue {
    frames: VecDeque<Bytes>,
    cap: usize,
    dropping_until_idr: bool,
}

impl VideoRelayQueue {
    fn new(cap: usize) -> Self {
        Self {
            frames: VecDeque::with_capacity(cap),
            cap: cap.max(1),
            dropping_until_idr: false,
        }
    }

    fn push(&mut self, frame: Bytes) {
        let is_idr = relaydesk_proto::is_encoded_video_keyframe(&frame);
        if is_idr {
            if self.dropping_until_idr || self.frames.len() >= 2 {
                self.frames.clear();
            }
            self.dropping_until_idr = false;
            self.frames.push_back(frame);
            return;
        }
        if self.dropping_until_idr {
            return;
        }
        if self.frames.len() >= self.cap {
            self.dropping_until_idr = true;
            return;
        }
        self.frames.push_back(frame);
    }

    fn pop(&mut self) -> Option<Bytes> {
        self.frames.pop_front()
    }
}

/// Bounded IDR-aware forwarding for the video channel.
/// Protects VPS RAM, avoids H.264 P-frame corruption, and keeps latency low on slow links.
async fn bridge_video_drop_stale(
    host_ws: WebSocket,
    viewer_ws: WebSocket,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let (mut h_tx, mut h_rx) = host_ws.split();
    let (mut v_tx, mut v_rx) = viewer_ws.split();

    let queue = Arc::new(Mutex::new(VideoRelayQueue::new(VIDEO_QUEUE_CAP)));
    let notify = Arc::new(Notify::new());
    let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let q_in = Arc::clone(&queue);
    let n_in = Arc::clone(&notify);
    let c_in = Arc::clone(&closed);

    let q_out = Arc::clone(&queue);
    let n_out = Arc::clone(&notify);
    let c_out = Arc::clone(&closed);

    let cancelled = {
        let host_reader = async {
            while let Some(Ok(msg)) = h_rx.next().await {
                match msg {
                    Message::Binary(data) => {
                        if let Ok(mut guard) = q_in.lock() {
                            guard.push(data);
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

        let viewer_writer = async {
            loop {
                let next_frame = q_out.lock().ok().and_then(|mut guard| guard.pop());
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
        let viewer_reader = async {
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
            _ = wait_cancelled(&mut cancel_rx) => true,
            _ = async {
                tokio::select! {
                    _ = async {
                        host_reader.await;
                        std::future::pending::<()>().await;
                    } => {},
                    _ = viewer_writer => {},
                }
            } => false,
            _ = viewer_reader => false,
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
    use super::*;
    use relaydesk_proto::{VideoFrame, WireFrame};

    fn make_frame(keyframe: bool, tag: u8) -> Bytes {
        WireFrame::Video(VideoFrame {
            codec: relaydesk_proto::VideoCodec::H264,
            width: 1280,
            height: 720,
            keyframe,
            timestamp_ms: tag as u64,
            data: Bytes::from(vec![tag]),
        })
        .encode_bytes()
        .unwrap()
    }

    #[test]
    fn idr_aware_video_queue_drops_broken_p_frames_and_recovers_on_idr() {
        let mut q = VideoRelayQueue::new(3);
        let idr1 = make_frame(true, 1);
        let p2 = make_frame(false, 2);
        let p3 = make_frame(false, 3);
        let p4 = make_frame(false, 4);
        let p5 = make_frame(false, 5);
        let idr6 = make_frame(true, 6);
        let p7 = make_frame(false, 7);

        q.push(idr1.clone());
        q.push(p2.clone());
        q.push(p3.clone());
        // Overflow: p4 triggers dropping_until_idr, and p5 is suppressed cleanly.
        q.push(p4);
        q.push(p5);
        assert!(q.dropping_until_idr);
        assert_eq!(q.frames.len(), 3);

        // Fresh IDR flushes stale queue immediately and restores P-frame forwarding.
        q.push(idr6.clone());
        assert!(!q.dropping_until_idr);
        q.push(p7.clone());
        assert_eq!(q.pop(), Some(idr6));
        assert_eq!(q.pop(), Some(p7));
        assert_eq!(q.pop(), None);
    }
}
