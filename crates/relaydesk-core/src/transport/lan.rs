use crate::transport::{DualSessionTransport, FrameChannel, TransportKind};
use anyhow::{Context, Result, bail};
use relaydesk_proto::{
    DirectHandshake, DirectHandshakeReply, DirectRejectReason, LAN_DISCOVERY_PORT, LanBeacon,
    PROTOCOL_VERSION, SessionChannel, SessionMode,
};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tracing::{debug, warn};

/// Structured error returned when a host explicitly rejects a direct LAN connection during handshake.
#[derive(Debug, thiserror::Error)]
pub enum DirectConnectError {
    #[error("{message}")]
    Rejected {
        reason: DirectRejectReason,
        message: String,
    },
}

impl DirectConnectError {
    pub fn reason(&self) -> DirectRejectReason {
        match self {
            Self::Rejected { reason, .. } => *reason,
        }
    }
}

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_HANDSHAKE_LEN: usize = 2048;
/// Admin-scoped IPv4 multicast group used alongside subnet directed & limited broadcasts
/// so LAN discovery works reliably across multi-NIC Windows/Linux hosts and Wi-Fi routers.
const LAN_MULTICAST_ADDR: Ipv4Addr = Ipv4Addr::new(239, 255, 42, 99);

#[derive(Debug, Clone, PartialEq, Eq)]
struct LanInterface {
    name: String,
    ip: Ipv4Addr,
    netmask: Ipv4Addr,
    broadcast: Ipv4Addr,
    is_virtual: bool,
}

fn is_virtual_interface_name(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    const VIRTUAL_PATTERNS: &[&str] = &[
        "vethernet",
        "wsl",
        "hyper-v",
        "docker",
        "podman",
        "veth",
        "br-",
        "cni",
        "flannel",
        "virbr",
        "vbox",
        "virtualbox",
        "vmware",
        "vmnet",
        "utun",
        "tailscale",
        "zerotier",
        "hamachi",
        "radmin",
        "npcap",
        "bluetooth",
        "local area connection*",
    ];
    if VIRTUAL_PATTERNS.iter().any(|pat| n.contains(pat)) {
        return true;
    }
    n.starts_with("tun")
        || n.starts_with("tap")
        || n.starts_with("wg")
        || n.starts_with("zt")
        || n.starts_with("ts")
}

fn subnet_rank(ip: Ipv4Addr) -> u8 {
    let o = ip.octets();
    if o[0] == 192 && o[1] == 168 {
        0
    } else if o[0] == 10 {
        1
    } else if o[0] == 172 && (16..=31).contains(&o[1]) {
        2
    } else {
        3
    }
}

fn interface_sort_key(name: &str, ip: Ipv4Addr, is_p2p: bool) -> (u8, u8, String) {
    let virtual_rank = if is_p2p || is_virtual_interface_name(name) {
        1
    } else {
        0
    };
    (virtual_rank, subnet_rank(ip), ip.to_string())
}

fn compute_directed_broadcast(
    ip: Ipv4Addr,
    netmask: Ipv4Addr,
    reported: Option<Ipv4Addr>,
) -> Ipv4Addr {
    if let Some(b) = reported
        && !b.is_unspecified() && !b.is_loopback() && b != ip {
            return b;
        }
    let mask = u32::from(netmask);
    if mask != 0 && mask != u32::MAX {
        Ipv4Addr::from(u32::from(ip) | !mask)
    } else {
        Ipv4Addr::BROADCAST
    }
}

fn local_lan_interfaces() -> Vec<LanInterface> {
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    let mut ranked: Vec<((u8, u8, String), LanInterface)> = Vec::new();
    for iface in ifaces {
        if iface.is_loopback() || matches!(iface.oper_status, if_addrs::IfOperStatus::Down) {
            continue;
        }
        if let if_addrs::IfAddr::V4(v4) = iface.addr {
            if v4.ip.is_link_local() || v4.ip.is_unspecified() {
                continue;
            }
            let key = interface_sort_key(&iface.name, v4.ip, iface.is_p2p);
            let is_virtual = key.0 > 0;
            let broadcast = compute_directed_broadcast(v4.ip, v4.netmask, v4.broadcast);
            ranked.push((
                key,
                LanInterface {
                    name: iface.name,
                    ip: v4.ip,
                    netmask: v4.netmask,
                    broadcast,
                    is_virtual,
                },
            ));
        }
    }
    ranked.sort_by(|a, b| a.0.cmp(&b.0));

    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for (_, item) in ranked {
        if seen.insert(item.ip) {
            out.push(item);
        }
    }
    out
}

/// Discover non-loopback, non-link-local IPv4 addresses on this host, ordered with physical
/// Wi-Fi/Ethernet LAN interfaces first and virtual adapters (WSL/Hyper-V/Docker/VPN) last.
pub fn local_lan_ipv4s() -> Vec<String> {
    local_lan_interfaces()
        .into_iter()
        .map(|iface| iface.ip.to_string())
        .collect()
}

fn addrs_match_local_subnets(
    target_addrs: &[String],
    local_subnets: &[(Ipv4Addr, Ipv4Addr)],
) -> bool {
    for raw in target_addrs {
        let Ok(target_ip) = raw.trim().parse::<Ipv4Addr>() else {
            continue;
        };
        if target_ip.is_loopback() {
            return true;
        }
        let target_bits = u32::from(target_ip);
        for &(local_ip, netmask) in local_subnets {
            let mask_bits = u32::from(netmask);
            if mask_bits == 0 {
                continue;
            }
            if (target_bits & mask_bits) == (u32::from(local_ip) & mask_bits) {
                return true;
            }
        }
    }
    false
}

/// Returns `true` when at least one `target_addrs` IPv4 address falls inside an active local
/// interface's subnet (or is loopback). Used to avoid waiting `LAN_HEAD_START` when the viewer
/// is clearly on a different subnet (e.g. mobile 4G/5G).
pub fn has_matching_local_subnet(target_addrs: &[String]) -> bool {
    let subnets: Vec<(Ipv4Addr, Ipv4Addr)> = local_lan_interfaces()
        .into_iter()
        .map(|iface| (iface.ip, iface.netmask))
        .collect();
    addrs_match_local_subnets(target_addrs, &subnets)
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

/// Ensures the listening socket is explicitly dropped before notifying `shutdown_and_wait`
/// callers, even when the accept task is aborted asynchronously.
struct AcceptSocketGuard {
    listener: Option<TcpListener>,
    closed_tx: watch::Sender<bool>,
}

impl Drop for AcceptSocketGuard {
    fn drop(&mut self) {
        drop(self.listener.take());
        let _ = self.closed_tx.send(true);
    }
}

/// Local TCP listener accepting LAN direct `(video, ctrl)` connections.
#[derive(Clone)]
pub struct DirectTcpListener {
    local_addr: SocketAddr,
    registry: Arc<Mutex<DirectRegistry>>,
    accept_abort: tokio::task::AbortHandle,
    accept_closed_rx: watch::Receiver<bool>,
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
        let (closed_tx, accept_closed_rx) = watch::channel(false);

        let reg_clone = Arc::clone(&registry);
        let handle = tokio::spawn(async move {
            let guard = AcceptSocketGuard {
                listener: Some(listener),
                closed_tx,
            };
            let Some(listener) = guard.listener.as_ref() else {
                return;
            };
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
                accept_closed_rx,
            },
            standalone_rx,
        ))
    }

    /// Stop accepting new LAN connections (non-blocking).
    pub fn shutdown(&self) {
        self.accept_abort.abort();
    }

    /// Stop accepting new LAN connections and wait until the underlying TCP socket is dropped
    /// so an immediate re-bind on the same port cannot race with asynchronous task cancellation.
    pub async fn shutdown_and_wait(&self) {
        self.accept_abort.abort();
        let mut rx = self.accept_closed_rx.clone();
        if *rx.borrow() {
            return;
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), rx.wait_for(|&closed| closed)).await;
    }

    pub fn port(&self) -> u16 {
        self.local_addr.port()
    }

    /// Update the static LAN direct PIN/token live without restarting the TCP listener or
    /// interrupting existing viewer sessions.
    pub async fn set_static_token(&self, token: Option<String>) {
        self.registry.lock().await.static_token = token;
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
        let msg = format!(
            "协议版本不兼容（客户端 v{}，被控端 v{}）",
            hs.protocol_version, PROTOCOL_VERSION
        );
        let _ = write_handshake_reply(
            &mut stream,
            &DirectHandshakeReply::Rejected {
                reason: DirectRejectReason::UnsupportedProtocol,
                message: msg.clone(),
            },
        )
        .await;
        bail!("unsupported protocol version {}", hs.protocol_version);
    }

    // Validate authorization under lock, then drop lock before sending the handshake reply.
    let reject_opt = {
        let guard = registry.lock().await;
        let is_invite = guard.pending_invites.contains_key(&hs.session_token);
        let static_tok = guard
            .static_token
            .as_deref()
            .filter(|tok| !tok.is_empty());
        let is_static = static_tok.is_some_and(|tok| tok == hs.session_token);
        if is_invite || is_static {
            None
        } else if static_tok.is_none() {
            Some((
                DirectRejectReason::PinNotConfigured,
                "被控端未设置局域网直连 PIN 码，请先在被控端首页配置 PIN 码".to_string(),
            ))
        } else {
            Some((
                DirectRejectReason::InvalidPin,
                "局域网直连 PIN 码错误，请检查对方设备设置的 PIN 码".to_string(),
            ))
        }
    };

    if let Some((reason, message)) = reject_opt {
        let _ = write_handshake_reply(
            &mut stream,
            &DirectHandshakeReply::Rejected {
                reason,
                message: message.clone(),
            },
        )
        .await;
        bail!("unauthorized LAN direct session token ({reason:?})");
    }

    write_handshake_reply(&mut stream, &DirectHandshakeReply::Ok).await?;

    if !hs.mode.uses_video() {
        if hs.channel != SessionChannel::Ctrl {
            bail!("unexpected video channel handshake for {:?}", hs.mode);
        }
        let transport = DualSessionTransport {
            kind: TransportKind::LanDirect,
            mode: hs.mode,
            video: None,
            ctrl: FrameChannel::from_tcp(stream),
        };
        let invite_tx = registry.lock().await.pending_invites.remove(&hs.session_token);
        if let Some(tx) = invite_tx {
            let _ = tx.send(transport);
        } else {
            let _ = standalone_tx.send(transport).await;
        }
        return Ok(());
    }

    let mut guard = registry.lock().await;
    // Sweep stale half-open pairs older than 15s.
    let now = Instant::now();
    guard
        .partials
        .retain(|_, p| now.duration_since(p.created_at) < Duration::from_secs(15));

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
            mode: SessionMode::Desktop,
            video: Some(FrameChannel::from_tcp(v)),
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

/// Attempt direct LAN TCP connections to all candidate `addrs` concurrently,
/// returning the fastest successful desktop dual-channel transport within `timeout`.
pub async fn connect_direct_lan(
    addrs: &[String],
    port: u16,
    session_token: &str,
    timeout: Duration,
) -> Result<DualSessionTransport> {
    connect_direct_lan_for_mode(addrs, port, session_token, timeout, SessionMode::Desktop).await
}

/// Attempt direct LAN TCP connections to all candidate `addrs` concurrently for `mode`
/// (`video + ctrl` for Desktop, single `ctrl` TCP stream for Terminal / FileTransfer).
pub async fn connect_direct_lan_for_mode(
    addrs: &[String],
    port: u16,
    session_token: &str,
    timeout: Duration,
    mode: SessionMode,
) -> Result<DualSessionTransport> {
    if addrs.is_empty() {
        bail!("no LAN addresses available");
    }
    if addrs.len() == 1 {
        let target = format!("{}:{port}", addrs[0]);
        return tokio::time::timeout(timeout, connect_direct_pair_for_mode(&target, session_token, mode))
            .await
            .map_err(|_| anyhow::anyhow!("LAN direct connect to {target} timed out"))?;
    }

    let mut set = tokio::task::JoinSet::new();
    for addr in addrs {
        let target = format!("{addr}:{port}");
        let tok = session_token.to_string();
        set.spawn(async move { connect_direct_pair_for_mode(&target, &tok, mode).await });
    }

    let mut last_err = anyhow::anyhow!("all LAN direct attempts failed");
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match tokio::time::timeout_at(deadline, set.join_next()).await {
            Ok(Some(Ok(Ok(transport)))) => {
                set.abort_all();
                return Ok(transport);
            }
            Ok(Some(Ok(Err(e)))) => {
                last_err = e;
            }
            Ok(Some(Err(e))) => {
                last_err = anyhow::anyhow!("LAN probe task failed: {e}");
            }
            Ok(None) => break,
            Err(_) => {
                set.abort_all();
                return Err(anyhow::anyhow!(
                    "LAN direct connect timed out across {} address(es)",
                    addrs.len()
                ));
            }
        }
    }
    Err(last_err)
}

async fn connect_direct_pair_for_mode(
    target: &str,
    session_token: &str,
    mode: SessionMode,
) -> Result<DualSessionTransport> {
    if !mode.uses_video() {
        let mut c = TcpStream::connect(target).await?;
        let _ = c.set_nodelay(true);
        let c_hs = DirectHandshake {
            protocol_version: PROTOCOL_VERSION,
            session_token: session_token.to_string(),
            channel: SessionChannel::Ctrl,
            mode,
        };
        write_handshake(&mut c, &c_hs).await?;
        if let DirectHandshakeReply::Rejected { reason, message } = read_handshake_reply(&mut c).await? {
            return Err(DirectConnectError::Rejected { reason, message }.into());
        }
        return Ok(DualSessionTransport {
            kind: TransportKind::LanDirect,
            mode,
            video: None,
            ctrl: FrameChannel::from_tcp(c),
        });
    }

    let (mut v, mut c) = tokio::try_join!(TcpStream::connect(target), TcpStream::connect(target))?;
    let _ = v.set_nodelay(true);
    let _ = c.set_nodelay(true);

    let v_hs = DirectHandshake {
        protocol_version: PROTOCOL_VERSION,
        session_token: session_token.to_string(),
        channel: SessionChannel::Video,
        mode,
    };
    let c_hs = DirectHandshake {
        protocol_version: PROTOCOL_VERSION,
        session_token: session_token.to_string(),
        channel: SessionChannel::Ctrl,
        mode,
    };
    tokio::try_join!(
        write_handshake(&mut v, &v_hs),
        write_handshake(&mut c, &c_hs),
    )?;

    let (v_reply, c_reply) = tokio::try_join!(
        read_handshake_reply(&mut v),
        read_handshake_reply(&mut c),
    )?;
    for reply in [c_reply, v_reply] {
        if let DirectHandshakeReply::Rejected { reason, message } = reply {
            return Err(DirectConnectError::Rejected { reason, message }.into());
        }
    }

    Ok(DualSessionTransport {
        kind: TransportKind::LanDirect,
        mode,
        video: Some(FrameChannel::from_tcp(v)),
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

async fn write_handshake_reply(
    stream: &mut TcpStream,
    reply: &DirectHandshakeReply,
) -> Result<()> {
    let payload = serde_json::to_vec(reply)?;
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

async fn read_handshake_reply(stream: &mut TcpStream) -> Result<DirectHandshakeReply> {
    let mut len_buf = [0u8; 2];
    match stream.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
            ) =>
        {
            // Keep transient connection drops non-fatal so auto-reconnect can recover across restarts.
            bail!("连接被对方意外关闭（对方可能正在重启或网络中断）");
        }
        Err(e) => return Err(e).context("reading LAN handshake reply failed"),
    }
    let len = u16::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_HANDSHAKE_LEN {
        bail!("invalid handshake reply length {len}");
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    let reply: DirectHandshakeReply = serde_json::from_slice(&buf)?;
    Ok(reply)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredLanPeer {
    pub device_id: String,
    pub name: String,
    pub os: String,
    pub ip: String,
    pub direct_port: u16,
    pub pin_configured: bool,
}

struct DiscoverySocketGuard {
    socket: Option<UdpSocket>,
    closed_tx: watch::Sender<bool>,
}

impl Drop for DiscoverySocketGuard {
    fn drop(&mut self) {
        drop(self.socket.take());
        let _ = self.closed_tx.send(true);
    }
}

struct DiscoveryMeta {
    name: String,
    pin_configured: bool,
}

/// Handle owning the UDP LAN discovery responder task so shutdown can wait until socket release.
pub struct LanDiscoveryHandle {
    abort_handle: tokio::task::AbortHandle,
    closed_rx: watch::Receiver<bool>,
    meta: Arc<Mutex<DiscoveryMeta>>,
}

impl LanDiscoveryHandle {
    pub fn abort(&self) {
        self.abort_handle.abort();
    }

    /// Update the advertised LAN device name and PIN-configured flag live without rebinding UDP.
    pub async fn update_meta(&self, name: String, pin_configured: bool) {
        let mut g = self.meta.lock().await;
        g.name = name;
        g.pin_configured = pin_configured;
    }

    pub async fn shutdown_and_wait(&self) {
        self.abort_handle.abort();
        let mut rx = self.closed_rx.clone();
        if *rx.borrow() {
            return;
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), rx.wait_for(|&closed| closed)).await;
    }
}

/// Spawn a background UDP responder on `LAN_DISCOVERY_PORT` so peers on the same LAN
/// can discover this host without any relay server.
pub async fn spawn_lan_discovery_responder(
    device_id: String,
    name: String,
    os: String,
    direct_port: u16,
    pin_configured: bool,
) -> Option<LanDiscoveryHandle> {
    spawn_lan_discovery_responder_on(
        LAN_DISCOVERY_PORT,
        device_id,
        name,
        os,
        direct_port,
        pin_configured,
    )
    .await
    .map(|(handle, _)| handle)
}

async fn spawn_lan_discovery_responder_on(
    listen_port: u16,
    device_id: String,
    name: String,
    os: String,
    direct_port: u16,
    pin_configured: bool,
) -> Option<(LanDiscoveryHandle, u16)> {
    let socket = match UdpSocket::bind((Ipv4Addr::UNSPECIFIED, listen_port)).await {
        Ok(s) => s,
        Err(e) => {
            warn!(error = %e, "LAN discovery responder port unavailable (another instance running?)");
            return None;
        }
    };
    let bound_port = socket.local_addr().map(|a| a.port()).unwrap_or(listen_port);
    let _ = socket.set_broadcast(true);

    // Join the admin-scoped multicast group on every active IPv4 interface (physical first)
    // so discovery succeeds even when a router or Windows multi-NIC setup drops 255.255.255.255.
    let ifaces = local_lan_interfaces();
    if ifaces.is_empty() {
        let _ = socket.join_multicast_v4(LAN_MULTICAST_ADDR, Ipv4Addr::UNSPECIFIED);
    } else {
        for iface in &ifaces {
            let _ = socket.join_multicast_v4(LAN_MULTICAST_ADDR, iface.ip);
        }
    }

    let (closed_tx, closed_rx) = watch::channel(false);
    let meta = Arc::new(Mutex::new(DiscoveryMeta {
        name,
        pin_configured,
    }));
    let meta_task = Arc::clone(&meta);
    let guard = DiscoverySocketGuard {
        socket: Some(socket),
        closed_tx,
    };
    let handle = tokio::spawn(async move {
        let guard = guard;
        let Some(socket) = guard.socket.as_ref() else {
            return;
        };
        let mut buf = [0u8; 1024];
        loop {
            let Ok((n, from)) = socket.recv_from(&mut buf).await else {
                break;
            };
            if let Some(LanBeacon::Ping { device_id: sender }) = LanBeacon::decode(&buf[..n]) {
                if sender == device_id {
                    continue;
                }
                let (cur_name, cur_pin_configured) = {
                    let m = meta_task.lock().await;
                    (m.name.clone(), m.pin_configured)
                };
                let pong = LanBeacon::Pong {
                    device_id: device_id.clone(),
                    name: cur_name,
                    os: os.clone(),
                    direct_port,
                    pin_configured: cur_pin_configured,
                };
                if let Ok(encoded) = pong.encode() {
                    let _ = socket.send_to(&encoded, from).await;
                }
            }
        }
    });
    Some((
        LanDiscoveryHandle {
            abort_handle: handle.abort_handle(),
            closed_rx,
            meta,
        },
        bound_port,
    ))
}

/// Broadcast LAN discovery pings across every active IPv4 interface (using subnet directed
/// broadcast, per-NIC limited broadcast, and IPv4 multicast with retransmissions) and collect
/// all replies within `timeout`.
pub async fn scan_lan_peers(
    self_device_id: &str,
    timeout: Duration,
) -> Result<Vec<DiscoveredLanPeer>> {
    scan_lan_peers_on(self_device_id, LAN_DISCOVERY_PORT, timeout, false).await
}

async fn scan_lan_peers_on(
    self_device_id: &str,
    discovery_port: u16,
    timeout: Duration,
    include_loopback: bool,
) -> Result<Vec<DiscoveredLanPeer>> {
    let ping = Arc::new(
        LanBeacon::Ping {
            device_id: self_device_id.to_string(),
        }
        .encode()?,
    );

    // Build one UDP socket bound to each active IPv4 interface so Windows never routes all
    // broadcasts into a lower-metric virtual NIC (such as `vEthernet (WSL)`).
    let mut probe_sockets: Vec<(Arc<UdpSocket>, Vec<SocketAddr>)> = Vec::new();
    let ifaces = local_lan_interfaces();

    for iface in &ifaces {
        if let Ok(sock) = UdpSocket::bind((iface.ip, 0)).await {
            let _ = sock.set_broadcast(true);
            let mut targets = Vec::with_capacity(3);
            let directed = SocketAddr::from((iface.broadcast, discovery_port));
            targets.push(directed);
            let limited = SocketAddr::from((Ipv4Addr::BROADCAST, discovery_port));
            if limited != directed {
                targets.push(limited);
            }
            if !iface.is_virtual {
                targets.push(SocketAddr::from((LAN_MULTICAST_ADDR, discovery_port)));
            }
            debug!(
                iface = %iface.name,
                ip = %iface.ip,
                broadcast = %iface.broadcast,
                virtual_nic = iface.is_virtual,
                "bound per-interface LAN discovery socket"
            );
            probe_sockets.push((Arc::new(sock), targets));
        }
    }

    if include_loopback
        && let Ok(sock) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await {
            probe_sockets.push((
                Arc::new(sock),
                vec![SocketAddr::from((Ipv4Addr::LOCALHOST, discovery_port))],
            ));
        }

    if probe_sockets.is_empty() {
        let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
        let _ = sock.set_broadcast(true);
        probe_sockets.push((
            Arc::new(sock),
            vec![
                SocketAddr::from((Ipv4Addr::BROADCAST, discovery_port)),
                SocketAddr::from((LAN_MULTICAST_ADDR, discovery_port)),
            ],
        ));
    }

    let (reply_tx, mut reply_rx) = mpsc::channel::<(Vec<u8>, SocketAddr)>(64);
    let mut tasks = tokio::task::JoinSet::new();

    for (sock, targets) in probe_sockets {
        let ping_send = Arc::clone(&ping);
        let sock_send = Arc::clone(&sock);
        let tx = reply_tx.clone();

        // Reader task for this interface socket.
        tasks.spawn(async move {
            let mut buf = [0u8; 1024];
            while let Ok((n, from)) = sock.recv_from(&mut buf).await {
                if tx.send((buf[..n].to_vec(), from)).await.is_err() {
                    break;
                }
            }
        });

        // Retransmit 3 waves across the scan window to overcome Wi-Fi DTIM broadcast loss.
        tasks.spawn(async move {
            let wave_interval = (timeout / 4).clamp(Duration::from_millis(80), Duration::from_millis(300));
            for wave in 0..3 {
                for &dst in &targets {
                    let _ = sock_send.send_to(&ping_send, dst).await;
                }
                if wave < 2 {
                    tokio::time::sleep(wave_interval).await;
                }
            }
        });
    }
    drop(reply_tx);

    let mut peers = HashMap::<String, DiscoveredLanPeer>::new();
    let deadline = tokio::time::Instant::now() + timeout;

    while let Ok(Some((pkt, from))) = tokio::time::timeout_at(deadline, reply_rx.recv()).await {
        if let Some(LanBeacon::Pong {
            device_id,
            name,
            os,
            direct_port,
            pin_configured,
        }) = LanBeacon::decode(&pkt)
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
                    pin_configured,
                },
            );
        }
    }

    tasks.abort_all();

    let mut out: Vec<_> = peers.into_values().collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interface_ranking_prioritizes_physical_wifi_over_wsl_virtual_nic() {
        let mut candidates = [
            ("vEthernet (WSL)", Ipv4Addr::new(172, 29, 112, 1), false),
            ("docker0", Ipv4Addr::new(172, 17, 0, 1), false),
            ("Wi-Fi", Ipv4Addr::new(192, 168, 1, 37), false),
            ("utun3", Ipv4Addr::new(10, 8, 0, 2), true),
        ];
        candidates.sort_by_key(|(name, ip, p2p)| interface_sort_key(name, *ip, *p2p));

        assert_eq!(candidates[0].0, "Wi-Fi");
        assert_eq!(candidates[0].1, Ipv4Addr::new(192, 168, 1, 37));
        assert!(is_virtual_interface_name("vEthernet (WSL)"));
        assert!(is_virtual_interface_name("Local Area Connection* 1"));
        assert!(!is_virtual_interface_name("Wi-Fi"));
        assert!(!is_virtual_interface_name("Ethernet"));
    }

    #[test]
    fn directed_broadcast_computes_exact_subnet_broadcast() {
        assert_eq!(
            compute_directed_broadcast(
                Ipv4Addr::new(192, 168, 1, 37),
                Ipv4Addr::new(255, 255, 255, 0),
                None,
            ),
            Ipv4Addr::new(192, 168, 1, 255)
        );
        assert_eq!(
            compute_directed_broadcast(
                Ipv4Addr::new(172, 29, 112, 1),
                Ipv4Addr::new(255, 255, 240, 0),
                None,
            ),
            Ipv4Addr::new(172, 29, 127, 255)
        );
    }

    #[tokio::test]
    async fn ctrl_only_direct_lan_pairs_single_tcp_stream_without_video() {
        let (listener, mut rx) = DirectTcpListener::bind(0, Some("ctrl-pin".into()))
            .await
            .unwrap();
        let port = listener.port();

        for mode in [SessionMode::Terminal, SessionMode::FileTransfer] {
            let client = connect_direct_lan_for_mode(
                &["127.0.0.1".to_string()],
                port,
                "ctrl-pin",
                Duration::from_secs(2),
                mode,
            )
            .await
            .expect("single-stream ctrl-only LAN connect should succeed");
            assert_eq!(client.kind, TransportKind::LanDirect);
            assert_eq!(client.mode, mode);
            assert!(client.video.is_none());

            let server = tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(server.mode, mode);
            assert!(server.video.is_none());
        }
        listener.shutdown();
    }

    #[tokio::test]
    async fn concurrent_connect_direct_lan_succeeds_when_first_candidate_unreachable() {
        let (listener, mut rx) = DirectTcpListener::bind(0, Some("pin-42".into()))
            .await
            .unwrap();
        let live_port = listener.port();

        // Pick an unused port on a non-routable/closed candidate first (127.0.0.2 or closed addr),
        // paired with live 127.0.0.1. Using a TEST-NET-1 IP (192.0.2.1) simulates a silent drop
        // like an unreachable WSL virtual subnet.
        let addrs = vec!["192.0.2.1".to_string(), "127.0.0.1".to_string()];
        let start = Instant::now();
        let client_transport =
            connect_direct_lan(&addrs, live_port, "pin-42", Duration::from_secs(2))
                .await
                .expect("concurrent probe should win immediately on 127.0.0.1");
        assert_eq!(client_transport.kind, TransportKind::LanDirect);
        // Should finish well before any silent-drop timeout on 192.0.2.1.
        assert!(start.elapsed() < Duration::from_millis(800));

        let server_transport = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(server_transport.kind, TransportKind::LanDirect);
        listener.shutdown();
    }

    #[tokio::test]
    async fn lan_discovery_responder_and_scanner_find_peer() {
        let (handle, port) = spawn_lan_discovery_responder_on(
            0,
            "peer-win10-b".into(),
            "Office-Win10-B".into(),
            "windows".into(),
            21121,
            true,
        )
        .await
        .expect("bind ephemeral discovery responder");

        let peers = scan_lan_peers_on("self-win10-a", port, Duration::from_millis(350), true)
            .await
            .unwrap();
        handle.abort();

        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].device_id, "peer-win10-b");
        assert_eq!(peers[0].name, "Office-Win10-B");
        assert_eq!(peers[0].direct_port, 21121);
        assert!(peers[0].pin_configured);
    }

    #[tokio::test]
    async fn direct_handshake_reports_pin_not_configured_and_invalid_pin() {
        // 1. Host with no PIN configured -> PinNotConfigured
        let (listener_no_pin, _rx1) = DirectTcpListener::bind(0, None).await.unwrap();
        let err1 = connect_direct_lan(
            &["127.0.0.1".to_string()],
            listener_no_pin.port(),
            "",
            Duration::from_secs(2),
        )
        .await
        .err()
        .expect("must reject when no PIN is configured");
        let typed1 = err1
            .downcast_ref::<DirectConnectError>()
            .expect("should return structured DirectConnectError");
        assert_eq!(typed1.reason(), DirectRejectReason::PinNotConfigured);
        listener_no_pin.shutdown();

        // 2. Host with PIN set -> wrong PIN returns InvalidPin
        let (listener_pin, _rx2) = DirectTcpListener::bind(0, Some("123456".into()))
            .await
            .unwrap();
        let err2 = connect_direct_lan(
            &["127.0.0.1".to_string()],
            listener_pin.port(),
            "wrong",
            Duration::from_secs(2),
        )
        .await
        .err()
        .expect("must reject wrong PIN");
        let typed2 = err2
            .downcast_ref::<DirectConnectError>()
            .expect("should return structured DirectConnectError");
        assert_eq!(typed2.reason(), DirectRejectReason::InvalidPin);
        listener_pin.shutdown();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rapid_rebind_after_shutdown_and_wait_never_hits_eaddrinuse() {
        let (first, _rx) = DirectTcpListener::bind(0, None).await.unwrap();
        let port = first.port();
        first.shutdown_and_wait().await;

        for iter in 0..30 {
            let (listener, _rx) = DirectTcpListener::bind(port, None)
                .await
                .unwrap_or_else(|e| panic!("rebind failed on iteration {iter}: {e:#}"));
            listener.shutdown_and_wait().await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rapid_udp_discovery_rebind_never_hits_eaddrinuse() {
        let (first, port) = spawn_lan_discovery_responder_on(
            0,
            "rebind-test".into(),
            "Test".into(),
            "linux".into(),
            21121,
            false,
        )
        .await
        .expect("initial UDP discovery bind");
        first.shutdown_and_wait().await;

        for iter in 0..20 {
            let (handle, got_port) = spawn_lan_discovery_responder_on(
                port,
                "rebind-test".into(),
                "Test".into(),
                "linux".into(),
                21121,
                false,
            )
            .await
            .unwrap_or_else(|| panic!("UDP discovery rebind failed on iteration {iter}"));
            assert_eq!(got_port, port);
            handle.shutdown_and_wait().await;
        }
    }

    #[test]
    fn addrs_match_local_subnets_distinguishes_same_lan_from_cellular_or_other_subnets() {
        let local_wifi = vec![(Ipv4Addr::new(192, 168, 1, 20), Ipv4Addr::new(255, 255, 255, 0))];
        let local_cellular = vec![(Ipv4Addr::new(10, 123, 45, 6), Ipv4Addr::new(255, 255, 255, 252))];

        assert!(addrs_match_local_subnets(
            &["192.168.1.50".to_string()],
            &local_wifi
        ));
        assert!(!addrs_match_local_subnets(
            &["192.168.1.50".to_string()],
            &local_cellular
        ));
        assert!(!addrs_match_local_subnets(
            &["192.168.2.50".to_string()],
            &local_wifi
        ));
        assert!(addrs_match_local_subnets(
            &["127.0.0.1".to_string()],
            &local_cellular
        ));
    }
}
