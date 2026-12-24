use crate::clipboard::{ClipboardChange, ClipboardSync};
use crate::codec::{BgraFrame, CodecPreference, create_decoder};
use crate::file_transfer::{FileTransferEngine, TransferEvent};
use crate::transport::{
    DualSessionTransport, TransportKind,
    api_client::RelayApiClient,
    lan::connect_direct_lan,
    ws_client::connect_relay_session,
};
use anyhow::Result;
use relaydesk_proto::{ControlMsg, DisplayInfo, FileEntry, FileTransferPurpose, WireFrame};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tracing::{info, warn};

const LAN_PROBE_TIMEOUT: Duration = Duration::from_millis(400);

#[derive(Debug)]
pub enum ViewerEvent {
    Connected {
        transport: TransportKind,
        hostname: String,
        os: String,
        width: u32,
        height: u32,
        decoder_backend: &'static str,
    },
    Frame(BgraFrame),
    Displays {
        displays: Vec<DisplayInfo>,
        active_index: u32,
    },
    CursorShape {
        width: u32,
        height: u32,
        hotspot_x: i32,
        hotspot_y: i32,
        bgra: Vec<u8>,
    },
    CursorPos {
        x_norm: f32,
        y_norm: f32,
        visible: bool,
    },
    Clipboard(String),
    FileList {
        path: String,
        parent: Option<String>,
        entries: Vec<FileEntry>,
        error: Option<String>,
    },
    TransferProgress {
        id: u64,
        name: String,
        done_bytes: u64,
        total_bytes: u64,
        is_upload: bool,
    },
    TransferFinished {
        id: u64,
        name: String,
        ok: bool,
        detail: String,
        is_upload: bool,
    },
    Notice(String),
    Stats {
        fps: f32,
        rtt_ms: u64,
        kbps: u32,
    },
    Disconnected(String),
}

enum ViewerCommand {
    SendControl(ControlMsg),
    UploadFile {
        local_path: PathBuf,
        remote_dest_dir: String,
    },
    DownloadFile {
        remote_path: String,
        local_dest_dir: PathBuf,
    },
    CancelTransfer(u64),
}

#[derive(Clone)]
pub struct ViewerHandle {
    cmd_tx: mpsc::Sender<ViewerCommand>,
    closed: Arc<AtomicBool>,
}

impl ViewerHandle {
    pub fn send_control(&self, msg: ControlMsg) {
        if !self.closed.load(Ordering::Relaxed) {
            let _ = self.cmd_tx.try_send(ViewerCommand::SendControl(msg));
        }
    }

    pub fn request_keyframe(&self) {
        self.send_control(ControlMsg::RequestKeyframe);
    }

    pub fn select_display(&self, index: u32) {
        self.send_control(ControlMsg::SelectDisplay { index });
    }

    pub fn list_files(&self, path: String) {
        self.send_control(ControlMsg::FileListRequest { path });
    }

    pub fn mkdir(&self, path: String) {
        self.send_control(ControlMsg::FileMkdirRequest { path });
    }

    pub fn delete_remote(&self, path: String) {
        self.send_control(ControlMsg::FileDeleteRequest { path });
    }

    pub fn upload_file(&self, local_path: PathBuf, remote_dest_dir: String) {
        if !self.closed.load(Ordering::Relaxed) {
            let _ = self.cmd_tx.try_send(ViewerCommand::UploadFile {
                local_path,
                remote_dest_dir,
            });
        }
    }

    pub fn download_file(&self, remote_path: String, local_dest_dir: PathBuf) {
        if !self.closed.load(Ordering::Relaxed) {
            let _ = self.cmd_tx.try_send(ViewerCommand::DownloadFile {
                remote_path,
                local_dest_dir,
            });
        }
    }

    pub fn cancel_transfer(&self, id: u64) {
        if !self.closed.load(Ordering::Relaxed) {
            let _ = self.cmd_tx.try_send(ViewerCommand::CancelTransfer(id));
        }
    }

    pub fn disconnect(&self) {
        self.closed.store(true, Ordering::Release);
    }
}

pub struct ViewerSession;

impl ViewerSession {
    /// Connect to a remote device registered on the relay server.
    /// Automatically probes LAN direct first (400ms timeout) and falls back to WSS relay.
    pub async fn connect_via_relay(
        api: &RelayApiClient,
        auth_token: &str,
        target_device_id: &str,
    ) -> Result<(ViewerHandle, mpsc::Receiver<ViewerEvent>)> {
        Self::connect_via_relay_with_codec(api, auth_token, target_device_id, CodecPreference::Auto)
            .await
    }

    pub async fn connect_via_relay_with_codec(
        api: &RelayApiClient,
        auth_token: &str,
        target_device_id: &str,
        codec_pref: CodecPreference,
    ) -> Result<(ViewerHandle, mpsc::Receiver<ViewerEvent>)> {
        let session = api.create_session(auth_token, target_device_id).await?;

        let transport = if let Some(port) = session.target_direct_port.filter(|_| !session.target_lan_addrs.is_empty()) {
            match connect_direct_lan(
                &session.target_lan_addrs,
                port,
                &session.session_token,
                LAN_PROBE_TIMEOUT,
            )
            .await
            {
                Ok(lan_t) => {
                    info!(%target_device_id, "viewer connected via LAN direct");
                    lan_t
                }
                Err(_) => {
                    info!(%target_device_id, "LAN direct unavailable; falling back to WSS relay");
                    connect_relay_session(
                        api.endpoint(),
                        &session.session_id,
                        &session.session_token,
                        "viewer",
                    )
                    .await?
                }
            }
        } else {
            connect_relay_session(
                api.endpoint(),
                &session.session_id,
                &session.session_token,
                "viewer",
            )
            .await?
        };

        Ok(Self::start_with_transport_and_codec(transport, codec_pref))
    }

    /// Connect directly to a LAN host `ip:port` with zero relay server involvement.
    pub async fn connect_direct_lan(
        ip: &str,
        port: u16,
        direct_token: &str,
    ) -> Result<(ViewerHandle, mpsc::Receiver<ViewerEvent>)> {
        Self::connect_direct_lan_with_codec(ip, port, direct_token, CodecPreference::Auto).await
    }

    pub async fn connect_direct_lan_with_codec(
        ip: &str,
        port: u16,
        direct_token: &str,
        codec_pref: CodecPreference,
    ) -> Result<(ViewerHandle, mpsc::Receiver<ViewerEvent>)> {
        let transport = connect_direct_lan(
            &[ip.to_string()],
            port,
            direct_token,
            Duration::from_secs(3),
        )
        .await?;
        Ok(Self::start_with_transport_and_codec(transport, codec_pref))
    }

    pub fn start_with_transport(
        transport: DualSessionTransport,
    ) -> (ViewerHandle, mpsc::Receiver<ViewerEvent>) {
        Self::start_with_transport_and_codec(transport, CodecPreference::Auto)
    }

    pub fn start_with_transport_and_codec(
        transport: DualSessionTransport,
        codec_pref: CodecPreference,
    ) -> (ViewerHandle, mpsc::Receiver<ViewerEvent>) {
        let (event_tx, event_rx) = mpsc::channel::<ViewerEvent>(16);
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<ViewerCommand>(256);
        let closed = Arc::new(AtomicBool::new(false));
        let handle = ViewerHandle {
            cmd_tx: cmd_tx.clone(),
            closed: Arc::clone(&closed),
        };

        let kind = transport.kind;
        let mut video_rx = transport.video.rx;
        let mut ctrl_tx = transport.ctrl.tx;
        let mut ctrl_rx = transport.ctrl.rx;

        tokio::spawn(async move {
            // Kick off the session immediately (also wakes the host's relay branch).
            if let Err(e) = ctrl_tx
                .send(&WireFrame::Control(ControlMsg::RequestKeyframe))
                .await
            {
                let _ = event_tx
                    .send(ViewerEvent::Disconnected(format!("handshake failed: {e}")))
                    .await;
                return;
            }

            let rtt_ms = Arc::new(AtomicU64::new(0));
            let bytes_in = Arc::new(AtomicU64::new(0));
            let frames_decoded = Arc::new(AtomicU64::new(0));

            // Dedicated blocking H.264 decode thread so UI & Tokio tasks never block.
            // The decoder is created *inside* this thread so VA-API (`!Send`) and Windows COM
            // Media Foundation handles stay bound to their owning OS thread.
            let (raw_nal_tx, raw_nal_rx) = std::sync::mpsc::sync_channel::<bytes::Bytes>(4);
            let (label_tx, label_rx) = tokio::sync::oneshot::channel::<&'static str>();
            let event_tx_dec = event_tx.clone();
            let cmd_tx_dec = cmd_tx.clone();
            let frames_dec = Arc::clone(&frames_decoded);

            let decode_thread = std::thread::spawn(move || {
                let mut decoder = match create_decoder(codec_pref) {
                    Ok((dec, backend)) => {
                        info!(decoder = backend.label(), "viewer H.264 decoder initialized");
                        let _ = label_tx.send(backend.label());
                        dec
                    }
                    Err(e) => {
                        warn!(error = %e, "failed to initialize requested decoder");
                        let _ = label_tx.send("Unavailable");
                        return;
                    }
                };
                while let Ok(nal) = raw_nal_rx.recv() {
                    match decoder.decode(&nal) {
                        Ok(Some(bgra)) => {
                            frames_dec.fetch_add(1, Ordering::Relaxed);
                            let _ = event_tx_dec.try_send(ViewerEvent::Frame(bgra));
                        }
                        Ok(None) => {}
                        Err(e) => {
                            warn!(error = %e, "H.264 decode error; requesting keyframe");
                            let _ = cmd_tx_dec.try_send(ViewerCommand::SendControl(
                                ControlMsg::RequestKeyframe,
                            ));
                        }
                    }
                }
            });

            let decoder_label = label_rx.await.unwrap_or("Unavailable");

            // Video receive task
            let bytes_in_v = Arc::clone(&bytes_in);
            let cmd_for_idr = cmd_tx.clone();
            let video_task = tokio::spawn(async move {
                while let Ok(Some(frame)) = video_rx.recv().await {
                    if let WireFrame::Video(vf) = frame {
                        bytes_in_v.fetch_add(vf.data.len() as u64, Ordering::Relaxed);
                        if raw_nal_tx.try_send(vf.data).is_err() {
                            // Decoder fell behind: ask for a fresh keyframe once caught up.
                            let _ = cmd_for_idr.try_send(ViewerCommand::SendControl(
                                ControlMsg::RequestKeyframe,
                            ));
                        }
                    }
                }
            });

            // Control + Ping + Stats + Clipboard + File Transfer loop
            let mut ping_tick = tokio::time::interval(Duration::from_secs(2));
            let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
            let mut last_stats_at = Instant::now();
            let mut clipboard = ClipboardSync::new();
            let mut file_engine = FileTransferEngine::new();
            let mut next_transfer_id: u64 = 1;
            let mut clip_tick = tokio::time::interval(Duration::from_millis(750));

            let reason = loop {
                if closed.load(Ordering::Acquire) {
                    break "disconnected by user".to_string();
                }
                tokio::select! {
                    _ = ping_tick.tick() => {
                        if ctrl_tx.send(&WireFrame::Control(ControlMsg::Ping(now_ms()))).await.is_err() {
                            break "control channel closed".to_string();
                        }
                    }
                    _ = stats_tick.tick() => {
                        let dt = last_stats_at.elapsed().as_secs_f32().max(0.1);
                        last_stats_at = Instant::now();
                        let frames = frames_decoded.swap(0, Ordering::Relaxed);
                        let bytes = bytes_in.swap(0, Ordering::Relaxed);
                        let _ = event_tx.try_send(ViewerEvent::Stats {
                            fps: frames as f32 / dt,
                            rtt_ms: rtt_ms.load(Ordering::Relaxed),
                            kbps: ((bytes as f32 * 8.0) / 1000.0 / dt) as u32,
                        });
                    }
                    _ = clip_tick.tick(), if clipboard.is_available() => {
                        match clipboard.poll_local_change() {
                            Some(ClipboardChange::Text(text)) => {
                                let _ = cmd_tx.try_send(ViewerCommand::SendControl(
                                    ControlMsg::ClipboardText { text },
                                ));
                            }
                            Some(ClipboardChange::ImagePng(png)) => {
                                let _ = cmd_tx.try_send(ViewerCommand::SendControl(
                                    ControlMsg::ClipboardImage { png },
                                ));
                                let _ = event_tx.try_send(ViewerEvent::Notice(
                                    "Clipboard image synced to remote".into(),
                                ));
                            }
                            Some(ClipboardChange::Files(paths)) => {
                                let batch_id = now_ms();
                                let batch_total = paths.len() as u32;
                                let mut send_failed = false;
                                for path in paths {
                                    next_transfer_id += 1;
                                    let (msgs, evs) = file_engine.start_outgoing(
                                        next_transfer_id,
                                        &path,
                                        String::new(),
                                        FileTransferPurpose::ClipboardStage {
                                            batch_id,
                                            batch_total,
                                        },
                                        true,
                                    );
                                    dispatch_transfer_events(&event_tx, &mut clipboard, evs).await;
                                    for m in msgs {
                                        if ctrl_tx.send(&WireFrame::Control(m)).await.is_err() {
                                            send_failed = true;
                                            break;
                                        }
                                    }
                                    if send_failed {
                                        break;
                                    }
                                }
                                if send_failed {
                                    break "control send failed".to_string();
                                }
                                let _ = event_tx.try_send(ViewerEvent::Notice(format!(
                                    "Syncing {batch_total} clipboard file(s) to remote..."
                                )));
                            }
                            None => {}
                        }
                    }
                    Some(cmd) = cmd_rx.recv() => {
                        match cmd {
                            ViewerCommand::SendControl(out_msg) => {
                                if ctrl_tx.send(&WireFrame::Control(out_msg)).await.is_err() {
                                    break "control send failed".to_string();
                                }
                            }
                            ViewerCommand::UploadFile { local_path, remote_dest_dir } => {
                                next_transfer_id += 1;
                                let (msgs, evs) = file_engine.start_outgoing(
                                    next_transfer_id,
                                    &local_path,
                                    remote_dest_dir,
                                    FileTransferPurpose::DirectSave,
                                    true,
                                );
                                dispatch_transfer_events(&event_tx, &mut clipboard, evs).await;
                                let mut failed = false;
                                for m in msgs {
                                    if ctrl_tx.send(&WireFrame::Control(m)).await.is_err() {
                                        failed = true;
                                        break;
                                    }
                                }
                                if failed {
                                    break "control send failed".to_string();
                                }
                            }
                            ViewerCommand::DownloadFile { remote_path, local_dest_dir } => {
                                next_transfer_id += 1;
                                let id = next_transfer_id;
                                file_engine.register_download_dest(id, local_dest_dir);
                                let req = ControlMsg::FileDownloadRequest {
                                    remote_path,
                                    transfer_id: id,
                                };
                                if ctrl_tx.send(&WireFrame::Control(req)).await.is_err() {
                                    break "control send failed".to_string();
                                }
                            }
                            ViewerCommand::CancelTransfer(id) => {
                                let cancel_msg = file_engine.cancel(id);
                                let _ = ctrl_tx.send(&WireFrame::Control(cancel_msg)).await;
                            }
                        }
                    }
                    incoming = ctrl_rx.recv() => {
                        match incoming {
                            Ok(Some(WireFrame::Control(msg))) => match msg {
                                ControlMsg::SessionHello { width, height, hostname, os, .. } => {
                                    let _ = event_tx.send(ViewerEvent::Connected {
                                        transport: kind,
                                        hostname,
                                        os,
                                        width,
                                        height,
                                        decoder_backend: decoder_label,
                                    }).await;
                                }
                                ControlMsg::DisplayList {
                                    displays,
                                    active_index,
                                } => {
                                    let _ = event_tx
                                        .send(ViewerEvent::Displays {
                                            displays,
                                            active_index,
                                        })
                                        .await;
                                }
                                ControlMsg::CursorShape {
                                    width,
                                    height,
                                    hotspot_x,
                                    hotspot_y,
                                    bgra,
                                } => {
                                    let _ = event_tx
                                        .send(ViewerEvent::CursorShape {
                                            width,
                                            height,
                                            hotspot_x,
                                            hotspot_y,
                                            bgra,
                                        })
                                        .await;
                                }
                                ControlMsg::CursorPos {
                                    x_norm,
                                    y_norm,
                                    visible,
                                } => {
                                    let _ = event_tx.try_send(ViewerEvent::CursorPos {
                                        x_norm,
                                        y_norm,
                                        visible,
                                    });
                                }
                                ControlMsg::ClipboardText { text } => {
                                    clipboard.set_from_remote(&text);
                                    let _ = event_tx.try_send(ViewerEvent::Clipboard(text));
                                }
                                ControlMsg::ClipboardImage { png } => {
                                    if clipboard.set_image_png_from_remote(&png) {
                                        let _ = event_tx.try_send(ViewerEvent::Notice(
                                            "Clipboard image received from remote".into(),
                                        ));
                                    }
                                }
                                ControlMsg::FileListResponse {
                                    path,
                                    parent,
                                    entries,
                                    error,
                                } => {
                                    let _ = event_tx
                                        .send(ViewerEvent::FileList {
                                            path,
                                            parent,
                                            entries,
                                            error,
                                        })
                                        .await;
                                }
                                msg @ (ControlMsg::FileTransferStart { .. }
                                | ControlMsg::FileTransferChunk { .. }
                                | ControlMsg::FileTransferAck { .. }
                                | ControlMsg::FileTransferFinish { .. }
                                | ControlMsg::FileTransferCancel { .. }) => {
                                    let (replies, evs) = file_engine.handle_message(msg);
                                    dispatch_transfer_events(&event_tx, &mut clipboard, evs).await;
                                    let mut failed = false;
                                    for r in replies {
                                        if ctrl_tx.send(&WireFrame::Control(r)).await.is_err() {
                                            failed = true;
                                            break;
                                        }
                                    }
                                    if failed {
                                        break "control send failed".to_string();
                                    }
                                }
                                ControlMsg::Pong(sent_ms) => {
                                    let rtt = now_ms().saturating_sub(sent_ms);
                                    rtt_ms.store(rtt, Ordering::Relaxed);
                                }
                                _ => {}
                            },
                            Ok(Some(_)) => {}
                            Ok(None) => break "remote closed connection".to_string(),
                            Err(e) => break format!("connection error: {e}"),
                        }
                    }
                }
            };

            closed.store(true, Ordering::Release);
            ctrl_tx.close().await;
            video_task.abort();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = decode_thread.join();
            })
            .await;
            let _ = event_tx.send(ViewerEvent::Disconnected(reason)).await;
        });

        (handle, event_rx)
    }
}

async fn dispatch_transfer_events(
    event_tx: &mpsc::Sender<ViewerEvent>,
    clipboard: &mut ClipboardSync,
    events: Vec<TransferEvent>,
) {
    for ev in events {
        match ev {
            TransferEvent::Progress {
                id,
                name,
                done_bytes,
                total_bytes,
                is_upload,
            } => {
                let _ = event_tx.try_send(ViewerEvent::TransferProgress {
                    id,
                    name,
                    done_bytes,
                    total_bytes,
                    is_upload,
                });
            }
            TransferEvent::Completed {
                id,
                name,
                saved_path,
                is_upload,
            } => {
                let detail = match saved_path {
                    Some(p) => format!("Saved to {}", p.display()),
                    None => "Transfer complete".to_string(),
                };
                let _ = event_tx
                    .send(ViewerEvent::TransferFinished {
                        id,
                        name,
                        ok: true,
                        detail,
                        is_upload,
                    })
                    .await;
            }
            TransferEvent::Failed {
                id,
                name,
                error,
                is_upload,
            } => {
                let _ = event_tx
                    .send(ViewerEvent::TransferFinished {
                        id,
                        name,
                        ok: false,
                        detail: error,
                        is_upload,
                    })
                    .await;
            }
            TransferEvent::ClipboardFilesReady(paths) => {
                let count = paths.len();
                if clipboard.set_files_from_remote(&paths) {
                    let _ = event_tx.try_send(ViewerEvent::Notice(format!(
                        "{count} clipboard file(s) ready to paste (Ctrl+V)"
                    )));
                }
            }
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
