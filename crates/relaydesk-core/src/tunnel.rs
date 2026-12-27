use anyhow::{Context, Result};
use relaydesk_proto::ControlMsg;
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

const TUNNEL_CHUNK_SIZE: usize = 32 * 1024;
const TUNNEL_WRITE_QUEUE: usize = 128;
const TUNNEL_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

fn send_ctrl_reliable(out: &mpsc::Sender<ControlMsg>, msg: ControlMsg) {
    match out.try_send(msg) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(msg)) => {
            let out = out.clone();
            tokio::spawn(async move {
                let _ = out.send(msg).await;
            });
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {}
    }
}

struct HostStreamEntry {
    write_tx: mpsc::Sender<Vec<u8>>,
    token: Arc<()>,
}

fn remove_host_stream_if_token(
    streams: &Mutex<HashMap<u32, HostStreamEntry>>,
    stream_id: u32,
    token: &Arc<()>,
) {
    if let Ok(mut guard) = streams.lock() {
        if guard
            .get(&stream_id)
            .is_some_and(|cur| Arc::ptr_eq(&cur.token, token))
        {
            guard.remove(&stream_id);
        }
    }
}

fn format_target_addr(host: &str, port: u16) -> String {
    if host.contains(':') && !(host.starts_with('[') && host.ends_with(']')) {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Host-side outbound TCP forwarder multiplexed over `ControlMsg::Tunnel*`.
pub struct HostTunnelManager {
    streams: Arc<Mutex<HashMap<u32, HostStreamEntry>>>,
    ctrl_out: mpsc::Sender<ControlMsg>,
}

impl HostTunnelManager {
    pub fn new(ctrl_out: mpsc::Sender<ControlMsg>) -> Self {
        Self {
            streams: Arc::new(Mutex::new(HashMap::new())),
            ctrl_out,
        }
    }

    #[cfg(test)]
    fn active_stream_count(&self) -> usize {
        self.streams.lock().map(|g| g.len()).unwrap_or(0)
    }

    pub fn handle_message(&mut self, msg: ControlMsg) {
        match msg {
            ControlMsg::TunnelOpen {
                stream_id,
                target_host,
                target_port,
            } => {
                let (write_tx, mut write_rx) = mpsc::channel::<Vec<u8>>(TUNNEL_WRITE_QUEUE);
                let token = Arc::new(());
                if let Ok(mut guard) = self.streams.lock() {
                    guard.insert(
                        stream_id,
                        HostStreamEntry {
                            write_tx,
                            token: Arc::clone(&token),
                        },
                    );
                }
                let streams = Arc::clone(&self.streams);
                let out = self.ctrl_out.clone();
                tokio::spawn(async move {
                    let connect_host = target_host
                        .strip_prefix('[')
                        .and_then(|s| s.strip_suffix(']'))
                        .unwrap_or(target_host.as_str());
                    let addr = format_target_addr(connect_host, target_port);
                    match tokio::time::timeout(
                        TUNNEL_CONNECT_TIMEOUT,
                        TcpStream::connect((connect_host, target_port)),
                    )
                    .await
                    {
                        Ok(Ok(stream)) => {
                            let still_active = streams
                                .lock()
                                .ok()
                                .is_some_and(|g| {
                                    g.get(&stream_id)
                                        .is_some_and(|cur| Arc::ptr_eq(&cur.token, &token))
                                });
                            if !still_active {
                                return;
                            }
                            let _ = stream.set_nodelay(true);
                            if out
                                .send(ControlMsg::TunnelOpened {
                                    stream_id,
                                    ok: true,
                                    error: None,
                                })
                                .await
                                .is_err()
                            {
                                remove_host_stream_if_token(&streams, stream_id, &token);
                                return;
                            }
                            let (mut r, mut w) = stream.into_split();
                            let out_r = out.clone();
                            let streams_r = Arc::clone(&streams);
                            let token_r = Arc::clone(&token);
                            let reader = tokio::spawn(async move {
                                let mut buf = vec![0u8; TUNNEL_CHUNK_SIZE];
                                loop {
                                    match r.read(&mut buf).await {
                                        Ok(0) | Err(_) => break,
                                        Ok(n) => {
                                            if out_r
                                                .send(ControlMsg::TunnelData {
                                                    stream_id,
                                                    data: buf[..n].to_vec(),
                                                })
                                                .await
                                                .is_err()
                                            {
                                                break;
                                            }
                                        }
                                    }
                                }
                                remove_host_stream_if_token(&streams_r, stream_id, &token_r);
                                send_ctrl_reliable(&out_r, ControlMsg::TunnelClose { stream_id });
                            });
                            let mut write_failed = false;
                            while let Some(chunk) = write_rx.recv().await {
                                if w.write_all(&chunk).await.is_err() {
                                    write_failed = true;
                                    break;
                                }
                            }
                            remove_host_stream_if_token(&streams, stream_id, &token);
                            let _ = w.shutdown().await;
                            reader.abort();
                            if write_failed {
                                send_ctrl_reliable(&out, ControlMsg::TunnelClose { stream_id });
                            }
                        }
                        Ok(Err(e)) => {
                            debug!(stream_id, %addr, error = %e, "host tunnel connect failed");
                            remove_host_stream_if_token(&streams, stream_id, &token);
                            let _ = out
                                .send(ControlMsg::TunnelOpened {
                                    stream_id,
                                    ok: false,
                                    error: Some(format!("connect {addr} failed: {e}")),
                                })
                                .await;
                        }
                        Err(_) => {
                            remove_host_stream_if_token(&streams, stream_id, &token);
                            let _ = out
                                .send(ControlMsg::TunnelOpened {
                                    stream_id,
                                    ok: false,
                                    error: Some(format!("connect {addr} timed out")),
                                })
                                .await;
                        }
                    }
                });
            }
            ControlMsg::TunnelData { stream_id, data } => {
                enum DataAction {
                    None,
                    Overflow,
                    Closed(Arc<()>),
                }
                let action = self
                    .streams
                    .lock()
                    .ok()
                    .and_then(|guard| {
                        guard.get(&stream_id).map(|entry| {
                            match entry.write_tx.try_send(data) {
                                Ok(()) => DataAction::None,
                                Err(mpsc::error::TrySendError::Full(_)) => DataAction::Overflow,
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    DataAction::Closed(Arc::clone(&entry.token))
                                }
                            }
                        })
                    })
                    .unwrap_or(DataAction::None);
                match action {
                    DataAction::None => {}
                    DataAction::Overflow => {
                        warn!(
                            stream_id,
                            "host tunnel write queue full; closing stream to prevent data corruption"
                        );
                        if let Ok(mut guard) = self.streams.lock() {
                            guard.remove(&stream_id);
                        }
                        send_ctrl_reliable(&self.ctrl_out, ControlMsg::TunnelClose { stream_id });
                    }
                    DataAction::Closed(token) => {
                        remove_host_stream_if_token(&self.streams, stream_id, &token);
                    }
                }
            }
            ControlMsg::TunnelClose { stream_id } => {
                if let Ok(mut guard) = self.streams.lock() {
                    guard.remove(&stream_id);
                }
            }
            _ => {}
        }
    }
}

impl Drop for HostTunnelManager {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.streams.lock() {
            guard.clear();
        }
    }
}

/// Snapshot of a viewer-side local TCP forwarding rule shown in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelRuleInfo {
    pub rule_id: u32,
    pub local_port: u16,
    pub target_host: String,
    pub target_port: u16,
    pub active_conns: u32,
    pub bytes_up: u64,
    pub bytes_down: u64,
}

#[derive(Default)]
struct RuleCounters {
    active_conns: AtomicU32,
    bytes_up: AtomicU64,
    bytes_down: AtomicU64,
}

struct ActiveRule {
    local_port: u16,
    target_host: String,
    target_port: u16,
    counters: Arc<RuleCounters>,
    listener_task: JoinHandle<()>,
}

enum ViewerStreamState {
    Pending {
        rule_id: u32,
        stream: TcpStream,
        counters: Arc<RuleCounters>,
    },
    Active {
        rule_id: u32,
        write_tx: mpsc::Sender<Vec<u8>>,
        counters: Arc<RuleCounters>,
        token: Arc<()>,
    },
}

pub struct AcceptedLocalConn {
    pub rule_id: u32,
    pub target_host: String,
    pub target_port: u16,
    pub stream: TcpStream,
}

fn remove_viewer_stream_if_token(
    streams: &Mutex<HashMap<u32, ViewerStreamState>>,
    stream_id: u32,
    token: &Arc<()>,
) {
    if let Ok(mut guard) = streams.lock() {
        let matches = matches!(
            guard.get(&stream_id),
            Some(ViewerStreamState::Active { token: cur, .. }) if Arc::ptr_eq(cur, token)
        );
        if matches {
            guard.remove(&stream_id);
        }
    }
}

/// Viewer-side local TCP port forwarding manager.
pub struct ViewerTunnelManager {
    next_rule_id: u32,
    next_stream_id: u32,
    rules: HashMap<u32, ActiveRule>,
    streams: Arc<Mutex<HashMap<u32, ViewerStreamState>>>,
    ctrl_out: mpsc::Sender<ControlMsg>,
    accept_tx: mpsc::Sender<AcceptedLocalConn>,
}

impl ViewerTunnelManager {
    pub fn new(
        ctrl_out: mpsc::Sender<ControlMsg>,
    ) -> (Self, mpsc::Receiver<AcceptedLocalConn>) {
        let (accept_tx, accept_rx) = mpsc::channel(64);
        (
            Self {
                next_rule_id: 1,
                next_stream_id: 1,
                rules: HashMap::new(),
                streams: Arc::new(Mutex::new(HashMap::new())),
                ctrl_out,
                accept_tx,
            },
            accept_rx,
        )
    }

    #[cfg(test)]
    fn active_stream_count(&self) -> usize {
        self.streams.lock().map(|g| g.len()).unwrap_or(0)
    }

    /// Bind `127.0.0.1:<local_port>` and forward incoming TCP connections to
    /// `<target_host>:<target_port>` on the remote host.
    pub async fn add_rule(
        &mut self,
        local_port: u16,
        target_host: String,
        target_port: u16,
    ) -> Result<TunnelRuleInfo> {
        let host = if target_host.trim().is_empty() {
            "127.0.0.1".to_string()
        } else {
            target_host.trim().to_string()
        };
        if target_port == 0 {
            anyhow::bail!("远端端口不能为 0");
        }
        let listener = TcpListener::bind(("127.0.0.1", local_port))
            .await
            .with_context(|| format!("无法监听本地端口 127.0.0.1:{local_port}"))?;
        let bound_port = listener.local_addr()?.port();

        let rule_id = self.next_rule_id;
        self.next_rule_id = self.next_rule_id.wrapping_add(1).max(1);
        let counters = Arc::new(RuleCounters::default());
        let accept_tx = self.accept_tx.clone();
        let h_clone = host.clone();

        let listener_task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _peer)) => {
                        let _ = stream.set_nodelay(true);
                        if accept_tx
                            .send(AcceptedLocalConn {
                                rule_id,
                                target_host: h_clone.clone(),
                                target_port,
                                stream,
                            })
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(e) => {
                        warn!(rule_id, error = %e, "local tunnel accept error");
                        break;
                    }
                }
            }
        });

        info!(
            rule_id,
            local_port = bound_port,
            remote = %format!("{host}:{target_port}"),
            "started TCP tunnel rule"
        );
        self.rules.insert(
            rule_id,
            ActiveRule {
                local_port: bound_port,
                target_host: host.clone(),
                target_port,
                counters,
                listener_task,
            },
        );
        Ok(TunnelRuleInfo {
            rule_id,
            local_port: bound_port,
            target_host: host,
            target_port,
            active_conns: 0,
            bytes_up: 0,
            bytes_down: 0,
        })
    }

    pub fn remove_rule(&mut self, rule_id: u32) {
        if let Some(rule) = self.rules.remove(&rule_id) {
            rule.listener_task.abort();
        }
        let to_close: Vec<u32> = self
            .streams
            .lock()
            .map(|guard| {
                guard
                    .iter()
                    .filter_map(|(&sid, st)| {
                        let rid = match st {
                            ViewerStreamState::Pending { rule_id, .. }
                            | ViewerStreamState::Active { rule_id, .. } => *rule_id,
                        };
                        (rid == rule_id).then_some(sid)
                    })
                    .collect()
            })
            .unwrap_or_default();
        for sid in to_close {
            self.close_stream(sid, true);
        }
    }

    pub fn on_accepted(&mut self, conn: AcceptedLocalConn) {
        let Some(rule) = self.rules.get(&conn.rule_id) else {
            return;
        };
        let stream_id = self.next_stream_id;
        self.next_stream_id = self.next_stream_id.wrapping_add(1).max(1);
        let counters = Arc::clone(&rule.counters);
        let open_msg = ControlMsg::TunnelOpen {
            stream_id,
            target_host: conn.target_host,
            target_port: conn.target_port,
        };
        if let Err(err) = self.ctrl_out.try_send(open_msg) {
            warn!(stream_id, error = %err, "control queue busy; rejecting local tunnel connection");
            return;
        }
        if let Ok(mut guard) = self.streams.lock() {
            guard.insert(
                stream_id,
                ViewerStreamState::Pending {
                    rule_id: conn.rule_id,
                    stream: conn.stream,
                    counters,
                },
            );
        }
    }

    pub fn handle_remote_msg(&mut self, msg: ControlMsg) -> Option<String> {
        match msg {
            ControlMsg::TunnelOpened {
                stream_id,
                ok,
                error,
            } => {
                let pending = self
                    .streams
                    .lock()
                    .ok()
                    .and_then(|mut guard| guard.remove(&stream_id));
                let Some(ViewerStreamState::Pending {
                    rule_id,
                    stream,
                    counters,
                }) = pending
                else {
                    return None;
                };
                if !ok {
                    return error;
                }
                let (write_tx, mut write_rx) = mpsc::channel::<Vec<u8>>(TUNNEL_WRITE_QUEUE);
                let token = Arc::new(());
                if let Ok(mut guard) = self.streams.lock() {
                    guard.insert(
                        stream_id,
                        ViewerStreamState::Active {
                            rule_id,
                            write_tx,
                            counters: Arc::clone(&counters),
                            token: Arc::clone(&token),
                        },
                    );
                }
                counters.active_conns.fetch_add(1, Ordering::Relaxed);
                let c_read = Arc::clone(&counters);
                let out = self.ctrl_out.clone();
                let streams = Arc::clone(&self.streams);
                let (mut r, mut w) = stream.into_split();

                tokio::spawn(async move {
                    let out_r = out.clone();
                    let c_r = Arc::clone(&c_read);
                    let streams_r = Arc::clone(&streams);
                    let token_r = Arc::clone(&token);
                    let reader = tokio::spawn(async move {
                        let mut buf = vec![0u8; TUNNEL_CHUNK_SIZE];
                        loop {
                            match r.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    c_r.bytes_up.fetch_add(n as u64, Ordering::Relaxed);
                                    if out_r
                                        .send(ControlMsg::TunnelData {
                                            stream_id,
                                            data: buf[..n].to_vec(),
                                        })
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }
                            }
                        }
                        remove_viewer_stream_if_token(&streams_r, stream_id, &token_r);
                        send_ctrl_reliable(&out_r, ControlMsg::TunnelClose { stream_id });
                    });
                    let mut write_failed = false;
                    while let Some(chunk) = write_rx.recv().await {
                        if w.write_all(&chunk).await.is_err() {
                            write_failed = true;
                            break;
                        }
                    }
                    remove_viewer_stream_if_token(&streams, stream_id, &token);
                    let _ = w.shutdown().await;
                    reader.abort();
                    if write_failed {
                        send_ctrl_reliable(&out, ControlMsg::TunnelClose { stream_id });
                    }
                    c_read.active_conns.fetch_sub(1, Ordering::Relaxed);
                });
                None
            }
            ControlMsg::TunnelData { stream_id, data } => {
                enum DataAction {
                    None,
                    Overflow,
                    Closed(Arc<()>),
                }
                let data_len = data.len() as u64;
                let action = self
                    .streams
                    .lock()
                    .ok()
                    .and_then(|guard| match guard.get(&stream_id) {
                        Some(ViewerStreamState::Active {
                            write_tx,
                            counters,
                            token,
                            ..
                        }) => match write_tx.try_send(data) {
                            Ok(()) => {
                                counters.bytes_down.fetch_add(data_len, Ordering::Relaxed);
                                Some(DataAction::None)
                            }
                            Err(mpsc::error::TrySendError::Full(_)) => Some(DataAction::Overflow),
                            Err(mpsc::error::TrySendError::Closed(_)) => {
                                Some(DataAction::Closed(Arc::clone(token)))
                            }
                        },
                        _ => None,
                    })
                    .unwrap_or(DataAction::None);
                match action {
                    DataAction::None => {}
                    DataAction::Overflow => {
                        warn!(
                            stream_id,
                            "viewer tunnel write queue full; closing stream to prevent data corruption"
                        );
                        self.close_stream(stream_id, true);
                    }
                    DataAction::Closed(token) => {
                        remove_viewer_stream_if_token(&self.streams, stream_id, &token);
                    }
                }
                None
            }
            ControlMsg::TunnelClose { stream_id } => {
                self.close_stream(stream_id, false);
                None
            }
            _ => None,
        }
    }

    pub fn snapshot(&self) -> Vec<TunnelRuleInfo> {
        let mut out: Vec<TunnelRuleInfo> = self
            .rules
            .iter()
            .map(|(&rule_id, r)| TunnelRuleInfo {
                rule_id,
                local_port: r.local_port,
                target_host: r.target_host.clone(),
                target_port: r.target_port,
                active_conns: r.counters.active_conns.load(Ordering::Relaxed),
                bytes_up: r.counters.bytes_up.load(Ordering::Relaxed),
                bytes_down: r.counters.bytes_down.load(Ordering::Relaxed),
            })
            .collect();
        out.sort_by_key(|r| r.rule_id);
        out
    }

    fn close_stream(&mut self, stream_id: u32, notify_remote: bool) {
        if let Ok(mut guard) = self.streams.lock() {
            guard.remove(&stream_id);
        }
        if notify_remote {
            send_ctrl_reliable(&self.ctrl_out, ControlMsg::TunnelClose { stream_id });
        }
    }
}

impl Drop for ViewerTunnelManager {
    fn drop(&mut self) {
        for (_, rule) in self.rules.drain() {
            rule.listener_task.abort();
        }
        if let Ok(mut guard) = self.streams.lock() {
            guard.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tcp_tunnel_forwards_bidirectional_payload() {
        // Start a mock remote echo TCP server.
        let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_port = echo_listener.local_addr().unwrap().port();
        let echo_task = tokio::spawn(async move {
            let (mut sock, _) = echo_listener.accept().await.unwrap();
            let mut buf = [0u8; 256];
            let n = sock.read(&mut buf).await.unwrap();
            sock.write_all(&buf[..n]).await.unwrap();
        });

        let (v2h_tx, mut v2h_rx) = mpsc::channel(64);
        let (h2v_tx, mut h2v_rx) = mpsc::channel(64);

        let mut host_mgr = HostTunnelManager::new(h2v_tx);
        let (mut viewer_mgr, mut accept_rx) = ViewerTunnelManager::new(v2h_tx);

        let rule = viewer_mgr
            .add_rule(0, "127.0.0.1".into(), echo_port)
            .await
            .unwrap();

        let client_task = tokio::spawn(async move {
            let mut c = TcpStream::connect(("127.0.0.1", rule.local_port))
                .await
                .unwrap();
            c.write_all(b"hello-relaydesk-tunnel").await.unwrap();
            let mut resp = [0u8; 64];
            let n = c.read(&mut resp).await.unwrap();
            resp[..n].to_vec()
        });

        // Pump messages between viewer and host until client receives echo.
        tokio::pin!(client_task);
        let echoed = loop {
            tokio::select! {
                res = &mut client_task => break res.unwrap(),
                Some(conn) = accept_rx.recv() => viewer_mgr.on_accepted(conn),
                Some(m) = v2h_rx.recv() => host_mgr.handle_message(m),
                Some(m) = h2v_rx.recv() => { viewer_mgr.handle_remote_msg(m); }
            }
        };

        assert_eq!(echoed, b"hello-relaydesk-tunnel");
        let snap = viewer_mgr.snapshot();
        assert_eq!(snap.len(), 1);
        assert!(snap[0].bytes_up >= 22);
        assert!(snap[0].bytes_down >= 22);
        echo_task.abort();
    }

    #[tokio::test]
    async fn tunnel_cleans_streams_on_fin_connect_fail_and_overflow() {
        // 1. Local client FIN cleans both managers' `streams` and resets `active_conns` to 0.
        let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_port = echo_listener.local_addr().unwrap().port();
        let _server = tokio::spawn(async move {
            let (mut sock, _) = echo_listener.accept().await.unwrap();
            let mut buf = [0u8; 64];
            let _ = sock.read(&mut buf).await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let (v2h_tx, mut v2h_rx) = mpsc::channel(256);
        let (h2v_tx, mut h2v_rx) = mpsc::channel(256);
        let mut host_mgr = HostTunnelManager::new(h2v_tx);
        let (mut viewer_mgr, mut accept_rx) = ViewerTunnelManager::new(v2h_tx);
        let rule = viewer_mgr
            .add_rule(0, "127.0.0.1".into(), echo_port)
            .await
            .unwrap();

        let client = TcpStream::connect(("127.0.0.1", rule.local_port))
            .await
            .unwrap();
        let conn = accept_rx.recv().await.unwrap();
        viewer_mgr.on_accepted(conn);
        let open_msg = v2h_rx.recv().await.unwrap();
        host_mgr.handle_message(open_msg);
        let opened_msg = h2v_rx.recv().await.unwrap();
        viewer_mgr.handle_remote_msg(opened_msg);
        assert_eq!(viewer_mgr.active_stream_count(), 1);
        assert_eq!(host_mgr.active_stream_count(), 1);
        assert_eq!(viewer_mgr.snapshot()[0].active_conns, 1);

        // Close client socket (FIN) and pump close notification.
        drop(client);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            tokio::select! {
                Some(m) = v2h_rx.recv() => host_mgr.handle_message(m),
                Some(m) = h2v_rx.recv() => { viewer_mgr.handle_remote_msg(m); }
                _ = tokio::time::sleep(Duration::from_millis(20)) => {
                    if viewer_mgr.active_stream_count() == 0
                        && host_mgr.active_stream_count() == 0
                        && viewer_mgr.snapshot()[0].active_conns == 0
                    {
                        break;
                    }
                }
            }
        }
        assert_eq!(viewer_mgr.active_stream_count(), 0);
        assert_eq!(host_mgr.active_stream_count(), 0);
        assert_eq!(viewer_mgr.snapshot()[0].active_conns, 0);

        // 2. Host connect failure removes `stream_id` from `host_mgr.streams`.
        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = dead_listener.local_addr().unwrap().port();
        drop(dead_listener);
        host_mgr.handle_message(ControlMsg::TunnelOpen {
            stream_id: 99,
            target_host: "127.0.0.1".into(),
            target_port: dead_port,
        });
        let fail_msg = tokio::time::timeout(Duration::from_secs(2), h2v_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(fail_msg, ControlMsg::TunnelOpened { stream_id: 99, ok: false, .. }));
        assert_eq!(host_mgr.active_stream_count(), 0);

        // 3. Overflow on `TunnelData` closes the stream instead of silently dropping / counting bytes.
        let (full_tx, _hold_rx) = mpsc::channel::<Vec<u8>>(1);
        full_tx.try_send(vec![1u8; 4]).unwrap();
        let rule_counters = Arc::new(RuleCounters::default());
        viewer_mgr.streams.lock().unwrap().insert(
            77,
            ViewerStreamState::Active {
                rule_id: rule.rule_id,
                write_tx: full_tx,
                counters: Arc::clone(&rule_counters),
                token: Arc::new(()),
            },
        );
        viewer_mgr.handle_remote_msg(ControlMsg::TunnelData {
            stream_id: 77,
            data: vec![2u8; 1024],
        });
        assert_eq!(rule_counters.bytes_down.load(Ordering::Relaxed), 0);
        assert_eq!(viewer_mgr.active_stream_count(), 0);
        let close_msg = tokio::time::timeout(Duration::from_secs(1), v2h_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(close_msg, ControlMsg::TunnelClose { stream_id: 77 }));
    }

    #[tokio::test]
    async fn host_tunnel_formats_and_connects_unbracketed_ipv6() {
        assert_eq!(format_target_addr("::1", 8080), "[::1]:8080");
        assert_eq!(format_target_addr("127.0.0.1", 8080), "127.0.0.1:8080");
        assert_eq!(format_target_addr("[::1]", 8080), "[::1]:8080");

        let Ok(listener) = TcpListener::bind("[::1]:0").await else {
            return; // IPv6 loopback unavailable in this environment.
        };
        let port = listener.local_addr().unwrap().port();
        let (tx, mut rx) = mpsc::channel(8);
        let mut host_mgr = HostTunnelManager::new(tx);
        host_mgr.handle_message(ControlMsg::TunnelOpen {
            stream_id: 1,
            target_host: "::1".into(),
            target_port: port,
        });
        let opened = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(opened, ControlMsg::TunnelOpened { stream_id: 1, ok: true, .. }));
        host_mgr.handle_message(ControlMsg::TunnelClose { stream_id: 1 });
    }
}
