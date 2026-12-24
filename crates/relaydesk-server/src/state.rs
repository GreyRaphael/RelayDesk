use crate::db::Db;
use axum::extract::ws::WebSocket;
use relaydesk_proto::{DeviceInfo, ServerToAgent, SessionChannel};
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{RwLock, mpsc, oneshot};

const SESSION_TTL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerRole {
    Host,
    Viewer,
}

pub struct OnlineAgent {
    pub conn_id: u64,
    pub info: DeviceInfo,
    pub tx: mpsc::Sender<ServerToAgent>,
}

pub struct WaitingPeer {
    pub role: PeerRole,
    pub partner_tx: oneshot::Sender<WebSocket>,
}

pub struct PendingSession {
    pub owner: String,
    pub session_token: String,
    pub created_at: Instant,
    pub video: Option<WaitingPeer>,
    pub ctrl: Option<WaitingPeer>,
}

pub struct ServerState {
    pub db: Arc<Mutex<Db>>,
    pub jwt_secret: Arc<Vec<u8>>,
    /// Key: `(username, device_id)`.
    pub agents: RwLock<HashMap<(String, String), OnlineAgent>>,
    /// Key: `session_id`.
    pub sessions: RwLock<HashMap<String, PendingSession>>,
    next_conn_id: AtomicU64,
}

impl ServerState {
    pub fn new(db: Db, jwt_secret: Vec<u8>) -> Self {
        Self {
            db: Arc::new(Mutex::new(db)),
            jwt_secret: Arc::new(jwt_secret),
            agents: RwLock::new(HashMap::new()),
            sessions: RwLock::new(HashMap::new()),
            next_conn_id: AtomicU64::new(1),
        }
    }

    pub fn next_conn_id(&self) -> u64 {
        self.next_conn_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Remove sessions older than `SESSION_TTL` that were never paired.
    pub async fn sweep_expired_sessions(&self) {
        let now = Instant::now();
        let mut sessions = self.sessions.write().await;
        sessions.retain(|_, s| now.duration_since(s.created_at) < SESSION_TTL);
    }

    pub fn channel_slot(session: &mut PendingSession, ch: SessionChannel) -> &mut Option<WaitingPeer> {
        match ch {
            SessionChannel::Video => &mut session.video,
            SessionChannel::Ctrl => &mut session.ctrl,
        }
    }
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
