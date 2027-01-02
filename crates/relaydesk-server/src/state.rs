use crate::db::Db;
use axum::extract::ws::WebSocket;
use relaydesk_proto::{DeviceInfo, ServerToAgent, SessionChannel, SessionMode};
use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, RwLock, mpsc, oneshot, watch};

pub const SESSION_TTL: Duration = Duration::from_secs(60);
const LOGIN_WINDOW: Duration = Duration::from_secs(300);
const MAX_FAILS_PER_USER_IP: usize = 10;
const MAX_FAILS_PER_IP: usize = 30;
const MAX_TRACKED_USER_IP_KEYS: usize = 4096;
const MAX_TRACKED_IP_KEYS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerRole {
    Host,
    Viewer,
}

pub struct OnlineAgent {
    pub conn_id: u64,
    pub info: DeviceInfo,
    pub client_ip: Option<IpAddr>,
    pub tx: mpsc::Sender<ServerToAgent>,
    pub kick: Arc<Notify>,
}

pub struct WaitingPeer {
    pub role: PeerRole,
    pub partner_tx: oneshot::Sender<WebSocket>,
}

/// Per-channel pairing state within a [`PendingSession`].
/// Tracks one-time claim per role so session tokens cannot be replayed after pairing.
#[derive(Default)]
pub struct ChannelState {
    pub host_claimed: bool,
    pub viewer_claimed: bool,
    pub paired: bool,
    pub waiting: Option<WaitingPeer>,
}

impl ChannelState {
    pub fn claim_role(&mut self, role: PeerRole) -> bool {
        let claimed = match role {
            PeerRole::Host => &mut self.host_claimed,
            PeerRole::Viewer => &mut self.viewer_claimed,
        };
        if *claimed {
            false
        } else {
            *claimed = true;
            true
        }
    }
}

pub struct PendingSession {
    pub owner: String,
    pub target_device_id: String,
    pub session_token: String,
    pub mode: SessionMode,
    pub created_at: Instant,
    pub video: ChannelState,
    pub ctrl: ChannelState,
}

impl PendingSession {
    pub fn is_expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.created_at) >= SESSION_TTL
    }

    pub fn is_fully_paired(&self) -> bool {
        if self.mode.uses_video() {
            self.video.paired && self.ctrl.paired
        } else {
            self.ctrl.paired
        }
    }

    pub fn channel_mut(&mut self, ch: SessionChannel) -> &mut ChannelState {
        match ch {
            SessionChannel::Video => &mut self.video,
            SessionChannel::Ctrl => &mut self.ctrl,
        }
    }
}

/// Active (or pairing) relay bridge tracked for immediate cancellation on kick/revocation.
pub struct ActiveBridge {
    pub owner: String,
    pub device_id: String,
    pub cancel_tx: watch::Sender<bool>,
}

/// Lightweight bounded in-memory sliding-window rate limiter for failed logins (zero extra dependencies).
pub struct LoginRateLimiter {
    by_user_ip: HashMap<(String, String), VecDeque<Instant>>,
    by_ip: HashMap<String, VecDeque<Instant>>,
    max_ip_keys: usize,
    max_user_ip_keys: usize,
}

impl Default for LoginRateLimiter {
    fn default() -> Self {
        Self::with_limits(MAX_TRACKED_IP_KEYS, MAX_TRACKED_USER_IP_KEYS)
    }
}

impl LoginRateLimiter {
    pub fn with_limits(max_ip_keys: usize, max_user_ip_keys: usize) -> Self {
        Self {
            by_user_ip: HashMap::new(),
            by_ip: HashMap::new(),
            max_ip_keys: max_ip_keys.max(1),
            max_user_ip_keys: max_user_ip_keys.max(1),
        }
    }

    fn prune(queue: &mut VecDeque<Instant>, now: Instant) {
        while queue
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > LOGIN_WINDOW)
        {
            queue.pop_front();
        }
    }

    fn ensure_capacity<K: Eq + Hash + Clone>(
        map: &mut HashMap<K, VecDeque<Instant>>,
        key: &K,
        max_keys: usize,
        now: Instant,
    ) {
        if map.contains_key(key) || map.len() < max_keys {
            return;
        }
        map.retain(|_, q| {
            Self::prune(q, now);
            !q.is_empty()
        });
        if map.len() < max_keys {
            return;
        }
        // Evict lowest-count / oldest entries down to 75% capacity so active brute-force
        // lockouts stay enforced and map size remains strictly bounded (amortized O(1)).
        let target = (max_keys * 3) / 4;
        let to_evict = map.len().saturating_sub(target).max(1);
        let mut candidates: Vec<(usize, Option<Instant>, K)> = map
            .iter()
            .map(|(k, q)| (q.len(), q.back().copied(), k.clone()))
            .collect();
        if to_evict < candidates.len() {
            candidates.select_nth_unstable_by(to_evict, |a, b| {
                a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1))
            });
        }
        for (_, _, k) in candidates.into_iter().take(to_evict) {
            map.remove(&k);
        }
    }

    pub fn is_limited(&mut self, ip: &str, username: &str) -> bool {
        let now = Instant::now();
        if let Some(q) = self.by_ip.get_mut(ip) {
            Self::prune(q, now);
            if q.is_empty() {
                self.by_ip.remove(ip);
            } else if q.len() >= MAX_FAILS_PER_IP {
                return true;
            }
        }
        let key = (ip.to_string(), username.to_string());
        if let Some(q) = self.by_user_ip.get_mut(&key) {
            Self::prune(q, now);
            if q.is_empty() {
                self.by_user_ip.remove(&key);
            } else if q.len() >= MAX_FAILS_PER_USER_IP {
                return true;
            }
        }
        false
    }

    pub fn record_failure(&mut self, ip: &str, username: &str) {
        let now = Instant::now();
        let ip_key = ip.to_string();
        Self::ensure_capacity(&mut self.by_ip, &ip_key, self.max_ip_keys, now);
        let ip_q = self.by_ip.entry(ip_key.clone()).or_default();
        Self::prune(ip_q, now);
        if ip_q.len() >= MAX_FAILS_PER_IP {
            ip_q.pop_front();
        }
        ip_q.push_back(now);

        let user_key = (ip_key, username.to_string());
        Self::ensure_capacity(&mut self.by_user_ip, &user_key, self.max_user_ip_keys, now);
        let user_q = self.by_user_ip.entry(user_key).or_default();
        Self::prune(user_q, now);
        if user_q.len() >= MAX_FAILS_PER_USER_IP {
            user_q.pop_front();
        }
        user_q.push_back(now);
    }

    pub fn record_success(&mut self, ip: &str, username: &str) {
        self.by_user_ip
            .remove(&(ip.to_string(), username.to_string()));
    }

    pub fn tracked_key_counts(&self) -> (usize, usize) {
        (self.by_ip.len(), self.by_user_ip.len())
    }
}

pub struct ServerState {
    pub db: Arc<Mutex<Db>>,
    pub jwt_secret: Arc<Vec<u8>>,
    pub trust_proxy: bool,
    /// Key: `(username, device_id)`.
    pub agents: RwLock<HashMap<(String, String), OnlineAgent>>,
    /// Key: `session_id`.
    pub sessions: RwLock<HashMap<String, PendingSession>>,
    /// Active / pairing relay bridges keyed by unique bridge ID (`next_conn_id()`).
    pub active_bridges: Mutex<HashMap<u64, ActiveBridge>>,
    pub login_limiter: Mutex<LoginRateLimiter>,
    pub active_relay_channels: AtomicUsize,
    next_conn_id: AtomicU64,
}

impl ServerState {
    pub fn new(db: Db, jwt_secret: Vec<u8>) -> Self {
        Self {
            db: Arc::new(Mutex::new(db)),
            jwt_secret: Arc::new(jwt_secret),
            trust_proxy: false,
            agents: RwLock::new(HashMap::new()),
            sessions: RwLock::new(HashMap::new()),
            active_bridges: Mutex::new(HashMap::new()),
            login_limiter: Mutex::new(LoginRateLimiter::default()),
            active_relay_channels: AtomicUsize::new(0),
            next_conn_id: AtomicU64::new(1),
        }
    }

    pub fn with_trust_proxy(mut self, trust_proxy: bool) -> Self {
        self.trust_proxy = trust_proxy;
        self
    }

    pub fn next_conn_id(&self) -> u64 {
        self.next_conn_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn register_active_bridge(
        &self,
        owner: String,
        device_id: String,
    ) -> (u64, watch::Receiver<bool>) {
        let id = self.next_conn_id();
        let (cancel_tx, cancel_rx) = watch::channel(false);
        if let Ok(mut bridges) = self.active_bridges.lock() {
            bridges.insert(
                id,
                ActiveBridge {
                    owner,
                    device_id,
                    cancel_tx,
                },
            );
        }
        (id, cancel_rx)
    }

    pub fn unregister_active_bridge(&self, id: u64) {
        if let Ok(mut bridges) = self.active_bridges.lock() {
            bridges.remove(&id);
        }
    }

    pub fn cancel_bridges_for_user(&self, username: &str) -> usize {
        let mut cancelled = 0;
        if let Ok(bridges) = self.active_bridges.lock() {
            for bridge in bridges.values() {
                if bridge.owner == username {
                    bridge.cancel_tx.send_replace(true);
                    cancelled += 1;
                }
            }
        }
        cancelled
    }

    pub fn cancel_bridges_for_device(&self, username: &str, device_id: &str) -> usize {
        let mut cancelled = 0;
        if let Ok(bridges) = self.active_bridges.lock() {
            for bridge in bridges.values() {
                if bridge.owner == username && bridge.device_id == device_id {
                    bridge.cancel_tx.send_replace(true);
                    cancelled += 1;
                }
            }
        }
        cancelled
    }

    /// Remove sessions older than `SESSION_TTL` that were never paired.
    pub async fn sweep_expired_sessions(&self) {
        let now = Instant::now();
        let mut sessions = self.sessions.write().await;
        sessions.retain(|_, s| !s.is_expired(now));
    }

    /// Immediately disconnect every online agent, pending session, and active relay bridge owned by `username`.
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
        self.cancel_bridges_for_user(username);
        kicked.len()
    }

    /// Immediately disconnect a specific online device, its pending sessions, and active relay bridges.
    pub async fn kick_device(&self, username: &str, device_id: &str) -> bool {
        let removed = {
            let mut agents = self.agents.write().await;
            agents.remove(&(username.to_string(), device_id.to_string()))
        };
        if let Some(agent) = &removed {
            agent.kick.notify_one();
        }
        {
            let mut sessions = self.sessions.write().await;
            sessions.retain(|_, s| !(s.owner == username && s.target_device_id == device_id));
        }
        let cancelled = self.cancel_bridges_for_device(username, device_id);
        removed.is_some() || cancelled > 0
    }
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limiter_bounds_map_growth_under_ip_spray_and_preserves_blocked_attackers() {
        let mut limiter = LoginRateLimiter::default();
        // Lock out a real brute-force attacker first.
        for _ in 0..MAX_FAILS_PER_USER_IP {
            limiter.record_failure("198.51.100.42", "admin");
        }
        assert!(limiter.is_limited("198.51.100.42", "admin"));

        // Spray 6,000 unique IPs within the active window.
        for i in 0..6000u32 {
            let ip = format!("10.{}.{}.{}", (i >> 16) & 0xff, (i >> 8) & 0xff, i & 0xff);
            limiter.record_failure(&ip, "admin");
        }

        let (ip_keys, user_ip_keys) = limiter.tracked_key_counts();
        assert!(
            ip_keys <= MAX_TRACKED_IP_KEYS,
            "by_ip exceeded cap: {ip_keys}"
        );
        assert!(
            user_ip_keys <= MAX_TRACKED_USER_IP_KEYS,
            "by_user_ip exceeded cap: {user_ip_keys}"
        );
        // Active brute-force lockout must survive single-attempt IP spray eviction.
        assert!(limiter.is_limited("198.51.100.42", "admin"));
    }
}
