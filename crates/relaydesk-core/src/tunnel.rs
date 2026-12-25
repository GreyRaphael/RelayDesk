use anyhow::{Context, Result};
use relaydesk_proto::ControlMsg;
use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicU32, AtomicU64, Ordering},
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

const TUNNEL_CHUNK_SIZE: usize = 32 * 1024;
const TUNNEL_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Host-side outbound TCP forwarder multiplexed over `ControlMsg::Tunnel*`.
pub struct HostTunnelManager {
    streams: HashMap<u32, mpsc::Sender<Vec<u8>>>,
    ctrl_out: mpsc::Sender<ControlMsg>,
}

impl HostTunnelManager {
    pub fn new(ctrl_out: mpsc::Sender<ControlMsg>) -> Self {
        Self {
            streams: HashMap::new(),
            ctrl_out,
        }
    }

    pub fn handle_message(&mut self, msg: ControlMsg) {
        match msg {
            ControlMsg::TunnelOpen {
                stream_id,
                target_host,
                target_port,
            } => {
                let (write_tx, mut write_rx) = mpsc::channel::<Vec<u8>>(64);
                self.streams.insert(stream_id, write_tx);
                let out = self.ctrl_out.clone();
                tokio::spawn(async move {
                    let addr = format!("{target_host}:{target_port}");
                    match tokio::time::timeout(TUNNEL_CONNECT_TIMEOUT, TcpStream::connect(&addr))
                        .await
                    {
                        Ok(Ok(stream)) => {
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
                                return;
                            }
                            let (mut r, mut w) = stream.into_split();
                            let out_r = out.clone();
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
                                let _ = out_r.send(ControlMsg::TunnelClose { stream_id }).await;
                            });
                            while let Some(chunk) = write_rx.recv().await {
                                if w.write_all(&chunk).await.is_err() {
                                    break;
                                }
                            }
                            let _ = w.shutdown().await;
                            reader.abort();
                        }
                        Ok(Err(e)) => {
                            debug!(stream_id, %addr, error = %e, "host tunnel connect failed");
                            let _ = out
                                .send(ControlMsg::TunnelOpened {
                                    stream_id,
                                    ok: false,
                                    error: Some(format!("connect {addr} failed: {e}")),
                                })
                                .await;
                        }
                        Err(_) => {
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
                if let Some(tx) = self.streams.get(&stream_id) {
                    if tx.try_send(data).is_err() {
                        // Backpressure or closed stream.
                        debug!(stream_id, "host tunnel write queue full/closed");
                    }
                }
            }
            ControlMsg::TunnelClose { stream_id } => {
                self.streams.remove(&stream_id);
            }
            _ => {}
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
    },
}

pub struct AcceptedLocalConn {
    pub rule_id: u32,
    pub target_host: String,
    pub target_port: u16,
    pub stream: TcpStream,
}

/// Viewer-side local TCP port forwarding manager.
pub struct ViewerTunnelManager {
    next_rule_id: u32,
    next_stream_id: u32,
    rules: HashMap<u32, ActiveRule>,
    streams: HashMap<u32, ViewerStreamState>,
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
                streams: HashMap::new(),
                ctrl_out,
                accept_tx,
            },
            accept_rx,
        )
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
            .iter()
            .filter_map(|(&sid, st)| {
                let rid = match st {
                    ViewerStreamState::Pending { rule_id, .. }
                    | ViewerStreamState::Active { rule_id, .. } => *rule_id,
                };
                (rid == rule_id).then_some(sid)
            })
            .collect();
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
        self.streams.insert(
            stream_id,
            ViewerStreamState::Pending {
                rule_id: conn.rule_id,
                stream: conn.stream,
                counters,
            },
        );
        let _ = self.ctrl_out.try_send(ControlMsg::TunnelOpen {
            stream_id,
            target_host: conn.target_host,
            target_port: conn.target_port,
        });
    }

    pub fn handle_remote_msg(&mut self, msg: ControlMsg) -> Option<String> {
        match msg {
            ControlMsg::TunnelOpened {
                stream_id,
                ok,
                error,
            } => {
                let Some(ViewerStreamState::Pending {
                    rule_id,
                    stream,
                    counters,
                }) = self.streams.remove(&stream_id)
                else {
                    return None;
                };
                if !ok {
                    return error;
                }
                let (write_tx, mut write_rx) = mpsc::channel::<Vec<u8>>(64);
                counters.active_conns.fetch_add(1, Ordering::Relaxed);
                let c_read = Arc::clone(&counters);
                let out = self.ctrl_out.clone();
                let (mut r, mut w) = stream.into_split();

                tokio::spawn(async move {
                    let out_r = out.clone();
                    let c_r = Arc::clone(&c_read);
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
                        let _ = out_r.send(ControlMsg::TunnelClose { stream_id }).await;
                    });
                    while let Some(chunk) = write_rx.recv().await {
                        if w.write_all(&chunk).await.is_err() {
                            break;
                        }
                    }
                    let _ = w.shutdown().await;
                    reader.abort();
                    c_read.active_conns.fetch_sub(1, Ordering::Relaxed);
                });

                self.streams.insert(
                    stream_id,
                    ViewerStreamState::Active {
                        rule_id,
                        write_tx,
                        counters,
                    },
                );
                None
            }
            ControlMsg::TunnelData { stream_id, data } => {
                if let Some(ViewerStreamState::Active {
                    write_tx, counters, ..
                }) = self.streams.get(&stream_id)
                {
                    counters
                        .bytes_down
                        .fetch_add(data.len() as u64, Ordering::Relaxed);
                    let _ = write_tx.try_send(data);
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
        self.streams.remove(&stream_id);
        if notify_remote {
            let _ = self.ctrl_out.try_send(ControlMsg::TunnelClose { stream_id });
        }
    }
}

impl Drop for ViewerTunnelManager {
    fn drop(&mut self) {
        for (_, rule) in self.rules.drain() {
            rule.listener_task.abort();
        }
        self.streams.clear();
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
}
