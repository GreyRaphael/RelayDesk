use crate::auth::AuthUser;
use crate::http::{MaybeConnectInfo, resolve_client_ip_addr};
use crate::state::{OnlineAgent, ServerState, now_millis};
use axum::{
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::HeaderMap,
    response::IntoResponse,
};
use futures_util::{SinkExt, StreamExt};
use relaydesk_proto::{AgentToServer, DeviceInfo, ServerToAgent};
use std::net::IpAddr;
use std::sync::Arc;
use tokio::sync::{Notify, mpsc};
use tracing::{debug, info, warn};

const WS_AGENT_MAX_MESSAGE_SIZE: usize = 16 * 1024 * 1024;

pub async fn ws_agent_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<ServerState>>,
    MaybeConnectInfo(peer): MaybeConnectInfo,
    headers: HeaderMap,
    user: AuthUser,
) -> impl IntoResponse {
    let client_ip = resolve_client_ip_addr(&headers, peer, state.trust_proxy);
    ws.max_message_size(WS_AGENT_MAX_MESSAGE_SIZE)
        .max_frame_size(WS_AGENT_MAX_MESSAGE_SIZE)
        .on_upgrade(move |socket| handle_agent_socket(socket, state, user.username, client_ip))
}

async fn handle_agent_socket(
    socket: WebSocket,
    state: Arc<ServerState>,
    username: String,
    client_ip: Option<IpAddr>,
) {
    let conn_id = state.next_conn_id();
    let kick = Arc::new(Notify::new());
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<ServerToAgent>(32);

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = outbound_rx.recv().await {
            let Ok(text) = serde_json::to_string(&msg) else {
                continue;
            };
            if ws_tx.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    });

    let mut registered_device_id: Option<String> = None;

    loop {
        let frame = tokio::select! {
            _ = kick.notified() => {
                info!(%username, device_id = ?registered_device_id, "agent kicked by server");
                break;
            }
            next = ws_rx.next() => match next {
                Some(Ok(frame)) => frame,
                _ => break,
            }
        };
        match frame {
            Message::Text(text) => {
                let parsed: Result<AgentToServer, _> = serde_json::from_str(&text);
                match parsed {
                    Ok(AgentToServer::Register {
                        device_id,
                        name,
                        os,
                        lan_addrs,
                        direct_port,
                    }) => {
                        let info = DeviceInfo {
                            device_id: device_id.clone(),
                            name: name.clone(),
                            os,
                            lan_addrs,
                            direct_port,
                            online: true,
                            last_seen_ms: now_millis(),
                        };
                        let displaced = {
                            let mut agents = state.agents.write().await;
                            if let Some(prev_id) = registered_device_id.as_ref()
                                && prev_id != &device_id
                                && agents
                                    .get(&(username.clone(), prev_id.clone()))
                                    .is_some_and(|a| a.conn_id == conn_id)
                            {
                                agents.remove(&(username.clone(), prev_id.clone()));
                                info!(
                                    %username,
                                    old_device_id = %prev_id,
                                    new_device_id = %device_id,
                                    "removed previous device_id on re-register"
                                );
                            }
                            agents.insert(
                                (username.clone(), device_id.clone()),
                                OnlineAgent {
                                    conn_id,
                                    info,
                                    client_ip,
                                    tx: outbound_tx.clone(),
                                    kick: Arc::clone(&kick),
                                },
                            )
                        };
                        if let Some(prev) = displaced
                            && prev.conn_id != conn_id
                        {
                            prev.kick.notify_one();
                        }
                        registered_device_id = Some(device_id.clone());
                        info!(%username, %device_id, %name, "agent registered");
                        let _ = outbound_tx.send(ServerToAgent::Registered { device_id }).await;
                    }
                    Ok(AgentToServer::Heartbeat) => {
                        if let Some(dev_id) = &registered_device_id {
                            let mut agents = state.agents.write().await;
                            if let Some(agent) = agents.get_mut(&(username.clone(), dev_id.clone())) {
                                agent.info.last_seen_ms = now_millis();
                            }
                        }
                        let _ = outbound_tx.send(ServerToAgent::Pong).await;
                    }
                    Ok(AgentToServer::SessionAccepted { session_id }) => {
                        debug!(%username, %session_id, "agent accepted session");
                    }
                    Ok(AgentToServer::SessionRejected { session_id, reason }) => {
                        warn!(%username, %session_id, %reason, "agent rejected session");
                        let mut sessions = state.sessions.write().await;
                        if sessions.get(&session_id).is_some_and(|s| s.owner == username) {
                            sessions.remove(&session_id);
                        }
                    }
                    Err(e) => {
                        let _ = outbound_tx
                            .send(ServerToAgent::Error {
                                message: format!("invalid message: {e}"),
                            })
                            .await;
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    writer_task.abort();

    if let Some(device_id) = registered_device_id {
        let mut agents = state.agents.write().await;
        if agents
            .get(&(username.clone(), device_id.clone()))
            .is_some_and(|a| a.conn_id == conn_id)
        {
            agents.remove(&(username.clone(), device_id.clone()));
            info!(%username, %device_id, "agent disconnected");
        }
    }
}
