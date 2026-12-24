use crate::transport::{DualSessionTransport, FrameChannel, TransportKind};
use anyhow::{Context, Result, bail};
use relaydesk_proto::{
    DirectHandshake, LAN_DISCOVERY_PORT, LanBeacon, PROTOCOL_VERSION, SessionChannel,
};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Mutex, mpsc, oneshot};
use tracing::{debug, warn};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HANDSHAKE_LEN: usize = 2048;

/// Discover non-loopback, non-link-local IPv4 addresses on this host.
pub fn local_lan_ipv4s() -> Vec<String> {
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    let mut addrs = Vec::new();
    for iface in ifaces {
        if iface.is_loopback() {
            continue;
        }
        if let IpAddr::V4(v4) = iface.ip() {
            if !v4.is_link_local() && !v4.is_unspecified() {
                addrs.push(v4.to_string());
            }
        }
    }
    addrs.sort();
    addrs.dedup();
    addrs
}

struct PartialDirect {
    video: Option<TcpStream>,
    ctrl: Option<TcpStream>,
    created_at: Instant,
}

struct DirectRegistry {
    /// One-shot session tokens granted by relay invites.
    pending_invites: HashMap<String, oneshot::Sender<DualSessionTransport>>,
    /// Partial half-connected TCP channels keyed by `(session_token, peer_ip)`.
    partials: HashMap<(String, IpAddr), PartialDirect>,
    /// Optional static token for zero-relay LAN direct mode (None disables uninvited direct access).
    static_token: Option<String>,
}

/// Local TCP listener accepting LAN direct `(video, ctrl)` connections.
#[derive(Clone)]
pub struct DirectTcpListener {
    local_addr: SocketAddr,
    registry: Arc<Mutex<DirectRegistry>>,
    accept_abort: tokio::task::AbortHandle,
}

impl DirectTcpListener {
    /// Start listening on `0.0.0.0:port` (pass `0` for an ephemeral port).
    /// Returns the listener handle and a receiver for standalone (static-token) LAN sessions.
    pub async fn bind(
        port: u16,
        static_token: Option<String>,
    ) -> Result<(Self, mpsc::Receiver<DualSessionTransport>)> {
        let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))
            .await
            .with_context(|| format!("failed to bind LAN direct TCP port {port}"))?;
        let local_addr = listener.local_addr()?;
        let registry = Arc::new(Mutex::new(DirectRegistry {
            pending_invites: HashMap::new(),
            partials: HashMap::new(),
            static_token,
        }));
        let (standalone_tx, standalone_rx) = mpsc::channel(8);

        let reg_clone = Arc::clone(&registry);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, peer)) = listener.accept().await else {
                    break;
                };
                let reg = Arc::clone(&reg_clone);
                let tx = standalone_tx.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_incoming_direct(stream, peer, reg, tx).await {
                        debug!(%peer, error = %e, "direct LAN connection rejected");
                    }
                });
            }
        });

        Ok((
            Self {
                local_addr,
                registry,
                accept_abort: handle.abort_handle(),
            },
            standalone_rx,
        ))
    }

    /// Stop accepting new LAN connections and release the bound TCP port immediately.
    pub fn shutdown(&self) {
        self.accept_abort.abort();
    }

    pub fn port(&self) -> u16 {
        self.local_addr.port()
    }

    /// Authorize a one-shot session token for LAN direct upgrade.
    pub async fn register_invite_token(
        &self,
        session_token: String,
    ) -> oneshot::Receiver<DualSessionTransport> {
        let (tx, rx) = oneshot::channel();
        let mut guard = self.registry.lock().await;
        guard.pending_invites.insert(session_token, tx);
        rx
    }

    pub async fn remove_invite_token(&self, session_token: &str) {
        let mut guard = self.registry.lock().await;
        guard.pending_invites.remove(session_token);
    }
}

async fn handle_incoming_direct(
    mut stream: TcpStream,
    peer: SocketAddr,
    registry: Arc<Mutex<DirectRegistry>>,
    standalone_tx: mpsc::Sender<DualSessionTransport>,
) -> Result<()> {
    let _ = stream.set_nodelay(true);
    let hs = tokio::time::timeout(HANDSHAKE_TIMEOUT, read_handshake(&mut stream)).await??;
    if hs.protocol_version != PROTOCOL_VERSION {
        bail!("unsupported protocol version {}", hs.protocol_version);
    }

    let mut guard = registry.lock().await;
    // Sweep stale half-open pairs older than 15s.
    let now = Instant::now();
    guard
        .partials
        .retain(|_, p| now.duration_since(p.created_at) < Duration::from_secs(15));

    let is_invite = guard.pending_invites.contains_key(&hs.session_token);
    let is_static = guard
        .static_token
        .as_deref()
        .is_some_and(|tok| !tok.is_empty() && tok == hs.session_token);
    if !is_invite && !is_static {
        bail!("unauthorized LAN direct session token");
    }

    let key = (hs.session_token.clone(), peer.ip());
    let entry = guard.partials.entry(key.clone()).or_insert_with(|| PartialDirect {
        video: None,
        ctrl: None,
        created_at: now,
    });
    match hs.channel {
        SessionChannel::Video => entry.video = Some(stream),
        SessionChannel::Ctrl => entry.ctrl = Some(stream),
    }

    if entry.video.is_some() && entry.ctrl.is_some() {
        let Some(completed) = guard.partials.remove(&key) else {
            return Ok(());
        };
        let (Some(v), Some(c)) = (completed.video, completed.ctrl) else {
            return Ok(());
        };
        let transport = DualSessionTransport {
            kind: TransportKind::LanDirect,
            video: FrameChannel::from_tcp(v),
            ctrl: FrameChannel::from_tcp(c),
        };
        if let Some(invite_tx) = guard.pending_invites.remove(&hs.session_token) {
            let _ = invite_tx.send(transport);
        } else {
            drop(guard);
            let _ = standalone_tx.send(transport).await;
        }
    }
    Ok(())
}

/// Attempt a direct LAN TCP connection to any of `addrs` on `port` within `timeout`.
pub async fn connect_direct_lan(
    addrs: &[String],
    port: u16,
    session_token: &str,
    timeout: Duration,
) -> Result<DualSessionTransport> {
    if addrs.is_empty() {
        bail!("no LAN addresses available");
    }

    let mut last_err = anyhow::anyhow!("all LAN direct attempts failed");
    for addr in addrs {
        let target = format!("{addr}:{port}");
        match tokio::time::timeout(
            timeout,
            connect_direct_pair(&target, session_token),
        )
        .await
        {
            Ok(Ok(transport)) => return Ok(transport),
            Ok(Err(e)) => last_err = e,
            Err(_) => last_err = anyhow::anyhow!("LAN direct connect to {target} timed out"),
        }
    }
    Err(last_err)
}

async fn connect_direct_pair(target: &str, session_token: &str) -> Result<DualSessionTransport> {
    let (mut v, mut c) = tokio::try_join!(TcpStream::connect(target), TcpStream::connect(target))?;
    let _ = v.set_nodelay(true);
    let _ = c.set_nodelay(true);

    write_handshake(
        &mut v,
        &DirectHandshake {
            protocol_version: PROTOCOL_VERSION,
            session_token: session_token.to_string(),
            channel: SessionChannel::Video,
        },
    )
    .await?;
    write_handshake(
        &mut c,
        &DirectHandshake {
            protocol_version: PROTOCOL_VERSION,
            session_token: session_token.to_string(),
            channel: SessionChannel::Ctrl,
        },
    )
    .await?;

    Ok(DualSessionTransport {
        kind: TransportKind::LanDirect,
        video: FrameChannel::from_tcp(v),
        ctrl: FrameChannel::from_tcp(c),
    })
}

async fn write_handshake(stream: &mut TcpStream, hs: &DirectHandshake) -> Result<()> {
    let payload = serde_json::to_vec(hs)?;
    let len = payload.len() as u16;
    stream.write_all(&len.to_be_bytes()).await?;
    stream.write_all(&payload).await?;
    stream.flush().await?;
    Ok(())
}

async fn read_handshake(stream: &mut TcpStream) -> Result<DirectHandshake> {
    let mut len_buf = [0u8; 2];
    stream.read_exact(&mut len_buf).await?;
    let len = u16::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_HANDSHAKE_LEN {
        bail!("invalid handshake length {len}");
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    let hs: DirectHandshake = serde_json::from_slice(&buf)?;
    Ok(hs)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredLanPeer {
    pub device_id: String,
    pub name: String,
    pub os: String,
    pub ip: String,
    pub direct_port: u16,
}

/// Spawn a background UDP responder on `LAN_DISCOVERY_PORT` so peers on the same LAN
/// can discover this host without any relay server.
pub async fn spawn_lan_discovery_responder(
    device_id: String,
    name: String,
    os: String,
    direct_port: u16,
) -> Option<tokio::task::JoinHandle<()>> {
    let socket = match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, LAN_DISCOVERY_PORT)).await {
        Ok(s) => s,
        Err(e) => {
            warn!(error = %e, "LAN discovery responder port unavailable (another instance running?)");
            return None;
        }
    };

    Some(tokio::spawn(async move {
        let mut buf = [0u8; 1024];
        loop {
            let Ok((n, from)) = socket.recv_from(&mut buf).await else {
                break;
            };
            if let Some(LanBeacon::Ping { device_id: sender }) = LanBeacon::decode(&buf[..n]) {
                if sender == device_id {
                    continue;
                }
                let pong = LanBeacon::Pong {
                    device_id: device_id.clone(),
                    name: name.clone(),
                    os: os.clone(),
                    direct_port,
                };
                if let Ok(encoded) = pong.encode() {
                    let _ = socket.send_to(&encoded, from).await;
                }
            }
        }
    }))
}

/// Broadcast a LAN discovery ping and collect all replies within `timeout`.
pub async fn scan_lan_peers(
    self_device_id: &str,
    timeout: Duration,
) -> Result<Vec<DiscoveredLanPeer>> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    socket.set_broadcast(true)?;
    let ping = LanBeacon::Ping {
        device_id: self_device_id.to_string(),
    }
    .encode()?;
    let broadcast_addr = SocketAddr::from((Ipv4Addr::BROADCAST, LAN_DISCOVERY_PORT));
    let _ = socket.send_to(&ping, broadcast_addr).await;

    let mut peers = HashMap::<String, DiscoveredLanPeer>::new();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf = [0u8; 1024];

    while let Ok(Ok((n, from))) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await
    {
        if let Some(LanBeacon::Pong {
            device_id,
            name,
            os,
            direct_port,
        }) = LanBeacon::decode(&buf[..n])
        {
            if device_id == self_device_id {
                continue;
            }
            peers.insert(
                device_id.clone(),
                DiscoveredLanPeer {
                    device_id,
                    name,
                    os,
                    ip: from.ip().to_string(),
                    direct_port,
                },
            );
        }
    }

    let mut out: Vec<_> = peers.into_values().collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}
