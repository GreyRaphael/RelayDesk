use crate::db::Db;
use axum::extract::ws::WebSocket;
use relaydesk_proto::{DeviceInfo, ServerToAgent, SessionChannel};
use std::collections::{HashMap, VecDeque};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, RwLock, mpsc, oneshot};

const SESSION_TTL: Duration = Duration::from_secs(60);
const LOGIN_WINDOW: Duration = Duration::from_secs(300);
const MAX_FAILS_PER_USER_IP: usize = 10;
const MAX_FAILS_PER_IP: usize = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerRole {
    Host,
    Viewer,
}

pub struct OnlineAgent {
    pub conn_id: u64,
    pub info: DeviceInfo,
    pub tx: mpsc::Sender<ServerToAgent>,
    pub kick: Arc<Notify>,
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

/// Lightweight in-memory sliding-window rate limiter for failed logins (zero extra dependencies).
#[derive(Default)]
pub struct LoginRateLimiter {
    by_user_ip: HashMap<(String, String), VecDeque<Instant>>,
    by_ip: HashMap<String, VecDeque<Instant>>,
}

impl LoginRateLimiter {
    fn prune(queue: &mut VecDeque<Instant>, now: Instant) {
        while queue
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > LOGIN_WINDOW)
        {
            queue.pop_front();
        }
    }

    pub fn is_limited(&mut self, ip: &str, username: &str) -> bool {
        let now = Instant::now();
        if let Some(q) = self.by_ip.get_mut(ip) {
            Self::prune(q, now);
            if q.len() >= MAX_FAILS_PER_IP {
                return true;
            }
        }
        let key = (ip.to_string(), username.to_string());
        if let Some(q) = self.by_user_ip.get_mut(&key) {
            Self::prune(q, now);
            if q.len() >= MAX_FAILS_PER_USER_IP {
                return true;
            }
        }
        false
    }

    pub fn record_failure(&mut self, ip: &str, username: &str) {
        let now = Instant::now();
        let ip_q = self.by_ip.entry(ip.to_string()).or_default();
        Self::prune(ip_q, now);
        ip_q.push_back(now);

        let user_q = self
            .by_user_ip
            .entry((ip.to_string(), username.to_string()))
            .or_default();
        Self::prune(user_q, now);
        user_q.push_back(now);

        // Bound map growth under distributed spray attacks.
        if self.by_user_ip.len() > 4096 {
            self.by_user_ip.retain(|_, q| {
                Self::prune(q, now);
                !q.is_empty()
            });
        }
        if self.by_ip.len() > 2048 {
            self.by_ip.retain(|_, q| {
                Self::prune(q, now);
                !q.is_empty()
            });
        }
    }

    pub fn record_success(&mut self, ip: &str, username: &str) {
        self.by_user_ip
            .remove(&(ip.to_string(), username.to_string()));
    }
}

pub struct ServerState {
    pub db: Arc<Mutex<Db>>,
    pub jwt_secret: Arc<Vec<u8>>,
    /// Key: `(username, device_id)`.
    pub agents: RwLock<HashMap<(String, String), OnlineAgent>>,
    /// Key: `session_id`.
    pub sessions: RwLock<HashMap<String, PendingSession>>,
    pub login_limiter: Mutex<LoginRateLimiter>,
    pub active_relay_channels: AtomicUsize,
    next_conn_id: AtomicU64,
}

impl ServerState {
    pub fn new(db: Db, jwt_secret: Vec<u8>) -> Self {
        Self {
            db: Arc::new(Mutex::new(db)),
            jwt_secret: Arc::new(jwt_secret),
            agents: RwLock::new(HashMap::new()),
            sessions: RwLock::new(HashMap::new()),
            login_limiter: Mutex::new(LoginRateLimiter::default()),
            active_relay_channels: AtomicUsize::new(0),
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

    /// Immediately disconnect every online agent and pending session owned by `username`.
    pub async fn kick_user(&self, username: &str) -> usize {
        let kicked: Vec<Arc<Notify>> = {
            let mut agents = self.agents.write().await;
            let keys: Vec<(String, String)> = agents
                .keys()
                .filter(|(owner, _)| owner == username)
                .cloned()
                .collect();
            let mut notifies = Vec::with_capacity(keys.len());
            for k in keys {
                if let Some(a) = agents.remove(&k) {
                    notifies.push(a.kick);
                }
            }
            notifies
        };
        for n in &kicked {
            n.notify_one();
        }
        {
            let mut sessions = self.sessions.write().await;
            sessions.retain(|_, s| s.owner != username);
        }
        kicked.len()
    }

    /// Immediately disconnect a specific online device owned by `username`.
    pub async fn kick_device(&self, username: &str, device_id: &str) -> bool {
        let removed = {
            let mut agents = self.agents.write().await;
            agents.remove(&(username.to_string(), device_id.to_string()))
        };
        if let Some(agent) = removed {
            agent.kick.notify_one();
            true
        } else {
            false
        }
    }

    pub fn channel_slot(
        session: &mut PendingSession,
        ch: SessionChannel,
    ) -> &mut Option<WaitingPeer> {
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
