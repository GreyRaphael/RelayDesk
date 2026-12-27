use anyhow::{Context, Result};
use relaydesk_proto::{ControlMsg, FileConflictPolicy, FileEntry, FileTransferPurpose};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Paced 64 KiB chunk size so file transfers never starve interactive mouse/keyboard input.
pub const FILE_CHUNK_SIZE: usize = 64 * 1024;
/// Maximum concurrent outgoing file streams so large folder transfers stay responsive.
const MAX_CONCURRENT_OUTGOING: usize = 2;
/// Virtual path listing Windows drive roots (`C:\`, `D:\`, ...).
pub const WINDOWS_DRIVES_VIRTUAL_PATH: &str = "__drives__";

#[derive(Debug, Clone)]
pub enum TransferEvent {
    Progress {
        id: u64,
        name: String,
        done_bytes: u64,
        total_bytes: u64,
        is_upload: bool,
    },
    Completed {
        id: u64,
        name: String,
        saved_path: Option<PathBuf>,
        is_upload: bool,
    },
    Failed {
        id: u64,
        name: String,
        error: String,
        is_upload: bool,
    },
    /// Fired once all files belonging to a remote clipboard copy batch have finished staging.
    ClipboardFilesReady(Vec<PathBuf>),
}

struct OutgoingTransfer {
    file: File,
    name: String,
    total_bytes: u64,
    sent_bytes: u64,
    is_upload: bool,
}

struct PendingOutgoing {
    id: u64,
    local_path: PathBuf,
    remote_name: String,
    dest_dir: String,
    purpose: FileTransferPurpose,
    conflict: FileConflictPolicy,
    is_upload: bool,
}

struct IncomingTransfer {
    file: File,
    final_path: PathBuf,
    name: String,
    total_bytes: u64,
    received_bytes: u64,
    purpose: FileTransferPurpose,
}

struct ClipboardBatch {
    expected: u32,
    staged_paths: Vec<PathBuf>,
}

/// Bidirectional stop-and-wait chunked file transfer & directory browser engine.
/// Supports single files, recursive directory transfers, conflict policies, and remote rename.
/// Shared symmetrically by both `HostEngine` and `ViewerSession`.
pub struct FileTransferEngine {
    outgoing: HashMap<u64, OutgoingTransfer>,
    pending_outgoing: VecDeque<PendingOutgoing>,
    incoming: HashMap<u64, IncomingTransfer>,
    /// Optional local destination directory overrides for viewer-initiated downloads keyed by `transfer_id`.
    download_dest_overrides: HashMap<u64, PathBuf>,
    /// Default local directory used for incoming `DirectSave` files when `dest_dir` is empty.
    default_download_dir: Option<PathBuf>,
    /// Default conflict policy for incoming `FileDownloadRequest` initiated by the peer.
    download_conflict: FileConflictPolicy,
    next_dir_sub_id: u64,
    clipboard_batches: HashMap<u64, ClipboardBatch>,
}

impl Default for FileTransferEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl FileTransferEngine {
    pub fn new() -> Self {
        Self {
            outgoing: HashMap::new(),
            pending_outgoing: VecDeque::new(),
            incoming: HashMap::new(),
            download_dest_overrides: HashMap::new(),
            default_download_dir: None,
            download_conflict: FileConflictPolicy::Rename,
            next_dir_sub_id: 100_000_000,
            clipboard_batches: HashMap::new(),
        }
    }

    pub fn set_default_download_dir(&mut self, dir: PathBuf) {
        self.default_download_dir = Some(dir);
    }

    pub fn set_download_conflict(&mut self, conflict: FileConflictPolicy) {
        self.download_conflict = conflict;
    }

    /// Record where a viewer-initiated download (`transfer_id`) should be saved locally.
    pub fn register_download_dest(&mut self, transfer_id: u64, dest_dir: PathBuf) {
        self.default_download_dir = Some(dest_dir.clone());
        self.download_dest_overrides.insert(transfer_id, dest_dir);
    }

    /// Begin streaming a local file to the remote peer.
    pub fn start_outgoing(
        &mut self,
        id: u64,
        local_path: &Path,
        dest_dir: String,
        purpose: FileTransferPurpose,
        is_upload: bool,
    ) -> (Vec<ControlMsg>, Vec<TransferEvent>) {
        self.start_outgoing_with_options(
            id,
            local_path,
            None,
            dest_dir,
            purpose,
            FileConflictPolicy::Rename,
            is_upload,
        )
    }

    /// Enqueue a local file or directory (recursively) for transfer with the given conflict policy.
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_outgoing_path(
        &mut self,
        alloc_id: &mut impl FnMut() -> u64,
        local_path: &Path,
        dest_dir: String,
        purpose: FileTransferPurpose,
        conflict: FileConflictPolicy,
        is_upload: bool,
    ) -> (Vec<ControlMsg>, Vec<TransferEvent>) {
        if local_path.is_file() {
            let id = alloc_id();
            let remote_name = local_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "file.bin".to_string());
            self.pending_outgoing.push_back(PendingOutgoing {
                id,
                local_path: local_path.to_path_buf(),
                remote_name,
                dest_dir,
                purpose,
                conflict,
                is_upload,
            });
            return self.pump_pending_outgoing();
        }

        if local_path.is_dir() {
            let root_name = local_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "folder".to_string());
            let mut files = Vec::new();
            let mut empty_dirs = Vec::new();
            collect_dir_recursive(local_path, &root_name, &mut files, &mut empty_dirs);

            let mut out_msgs = Vec::new();
            if is_upload && !dest_dir.trim().is_empty() && dest_dir != WINDOWS_DRIVES_VIRTUAL_PATH {
                let sep = if dest_dir.contains('\\') { '\\' } else { '/' };
                let base = dest_dir.trim_end_matches(['/', '\\']);
                for rel_dir in empty_dirs {
                    let remote_sub = if sep == '\\' {
                        rel_dir.replace('/', "\\")
                    } else {
                        rel_dir
                    };
                    let full = if base.is_empty() {
                        format!("/{remote_sub}")
                    } else {
                        format!("{base}{sep}{remote_sub}")
                    };
                    out_msgs.push(ControlMsg::FileMkdirRequest { path: full });
                }
            }

            if files.is_empty() {
                if !is_upload {
                    let id = alloc_id();
                    return (
                        vec![ControlMsg::FileTransferFinish {
                            id,
                            ok: true,
                            error: Some("empty folder".into()),
                        }],
                        vec![TransferEvent::Completed {
                            id,
                            name: root_name,
                            saved_path: None,
                            is_upload,
                        }],
                    );
                }
                return (out_msgs, Vec::new());
            }

            for (file_path, rel_name) in files {
                let id = alloc_id();
                self.pending_outgoing.push_back(PendingOutgoing {
                    id,
                    local_path: file_path,
                    remote_name: rel_name,
                    dest_dir: dest_dir.clone(),
                    purpose,
                    conflict,
                    is_upload,
                });
            }
            let (mut pumped_msgs, pumped_evs) = self.pump_pending_outgoing();
            out_msgs.append(&mut pumped_msgs);
            return (out_msgs, pumped_evs);
        }

        let id = alloc_id();
        let name = local_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| local_path.display().to_string());
        let err = format!("path not found: {}", local_path.display());
        (
            vec![ControlMsg::FileTransferFinish {
                id,
                ok: false,
                error: Some(err.clone()),
            }],
            vec![TransferEvent::Failed {
                id,
                name,
                error: err,
                is_upload,
            }],
        )
    }

    fn pump_pending_outgoing(&mut self) -> (Vec<ControlMsg>, Vec<TransferEvent>) {
        let mut all_msgs = Vec::new();
        let mut all_evs = Vec::new();
        while self.outgoing.len() < MAX_CONCURRENT_OUTGOING {
            let Some(next) = self.pending_outgoing.pop_front() else {
                break;
            };
            let (msgs, evs) = self.start_outgoing_with_options(
                next.id,
                &next.local_path,
                Some(next.remote_name),
                next.dest_dir,
                next.purpose,
                next.conflict,
                next.is_upload,
            );
            all_msgs.extend(msgs);
            all_evs.extend(evs);
        }
        (all_msgs, all_evs)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_outgoing_with_options(
        &mut self,
        id: u64,
        local_path: &Path,
        remote_name_override: Option<String>,
        dest_dir: String,
        purpose: FileTransferPurpose,
        conflict: FileConflictPolicy,
        is_upload: bool,
    ) -> (Vec<ControlMsg>, Vec<TransferEvent>) {
        let name = remote_name_override.unwrap_or_else(|| {
            local_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "file.bin".to_string())
        });

        let meta = match fs::metadata(local_path) {
            Ok(m) if m.is_file() => m,
            Ok(_) => {
                let err = format!("not a regular file: {}", local_path.display());
                return (
                    vec![ControlMsg::FileTransferFinish {
                        id,
                        ok: false,
                        error: Some(err.clone()),
                    }],
                    vec![TransferEvent::Failed {
                        id,
                        name,
                        error: err,
                        is_upload,
                    }],
                );
            }
            Err(e) => {
                let err = format!("cannot open {}: {e}", local_path.display());
                return (
                    vec![ControlMsg::FileTransferFinish {
                        id,
                        ok: false,
                        error: Some(err.clone()),
                    }],
                    vec![TransferEvent::Failed {
                        id,
                        name,
                        error: err,
                        is_upload,
                    }],
                );
            }
        };

        let mut file = match File::open(local_path) {
            Ok(f) => f,
            Err(e) => {
                let err = format!("open failed: {e}");
                return (
                    vec![ControlMsg::FileTransferFinish {
                        id,
                        ok: false,
                        error: Some(err.clone()),
                    }],
                    vec![TransferEvent::Failed {
                        id,
                        name,
                        error: err,
                        is_upload,
                    }],
                );
            }
        };

        let total_bytes = meta.len();
        let mut out_msgs = vec![ControlMsg::FileTransferStart {
            id,
            name: name.clone(),
            total_bytes,
            dest_dir,
            purpose,
            conflict,
        }];
        let mut events = vec![TransferEvent::Progress {
            id,
            name: name.clone(),
            done_bytes: 0,
            total_bytes,
            is_upload,
        }];

        if total_bytes == 0 {
            events.push(TransferEvent::Completed {
                id,
                name,
                saved_path: None,
                is_upload,
            });
            return (out_msgs, events);
        }

        let mut buf = vec![0u8; FILE_CHUNK_SIZE.min(total_bytes as usize)];
        match file.read(&mut buf) {
            Ok(n) if n > 0 => {
                buf.truncate(n);
                out_msgs.push(ControlMsg::FileTransferChunk {
                    id,
                    offset: 0,
                    data: buf,
                });
                self.outgoing.insert(
                    id,
                    OutgoingTransfer {
                        file,
                        name,
                        total_bytes,
                        sent_bytes: n as u64,
                        is_upload,
                    },
                );
            }
            Ok(_) => {}
            Err(e) => {
                let err = format!("read failed: {e}");
                out_msgs.push(ControlMsg::FileTransferFinish {
                    id,
                    ok: false,
                    error: Some(err.clone()),
                });
                events.push(TransferEvent::Failed {
                    id,
                    name,
                    error: err,
                    is_upload,
                });
            }
        }
        (out_msgs, events)
    }

    /// Cancel an active upload or download locally and return a cancel frame for the peer.
    pub fn cancel(&mut self, id: u64) -> ControlMsg {
        self.outgoing.remove(&id);
        self.pending_outgoing.retain(|p| p.id != id);
        self.download_dest_overrides.remove(&id);
        if let Some(inc) = self.incoming.remove(&id) {
            drop(inc.file);
            let _ = fs::remove_file(&inc.final_path);
        }
        ControlMsg::FileTransferCancel { id }
    }

    /// Process any file-browser or file-transfer `ControlMsg`, returning messages to send
    /// back over `ctrl` and local UI/clipboard events.
    pub fn handle_message(&mut self, msg: ControlMsg) -> (Vec<ControlMsg>, Vec<TransferEvent>) {
        match msg {
            ControlMsg::FileListRequest { path } => (vec![list_directory(&path)], Vec::new()),
            ControlMsg::FileMkdirRequest { path } => {
                let target = PathBuf::from(&path);
                let parent = target
                    .parent()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let mut resp = list_directory(&parent);
                if let Err(e) = fs::create_dir_all(&target) {
                    if let ControlMsg::FileListResponse { error, .. } = &mut resp {
                        *error = Some(format!("mkdir failed: {e}"));
                    }
                } else {
                    resp = list_directory(&parent);
                }
                (vec![resp], Vec::new())
            }
            ControlMsg::FileRenameRequest { old_path, new_path } => {
                let src = PathBuf::from(&old_path);
                let dst = PathBuf::from(&new_path);
                let parent = src
                    .parent()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let res = fs::rename(&src, &dst);
                let mut resp = list_directory(&parent);
                if let Err(e) = res {
                    if let ControlMsg::FileListResponse { error, .. } = &mut resp {
                        *error = Some(format!("rename failed: {e}"));
                    }
                }
                (vec![resp], Vec::new())
            }
            ControlMsg::FileDeleteRequest { path } => {
                let target = PathBuf::from(&path);
                let parent = target
                    .parent()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let res = remove_path_clearing_readonly(&target);
                let mut resp = list_directory(&parent);
                if let Err(e) = res {
                    if let ControlMsg::FileListResponse { error, .. } = &mut resp {
                        *error = Some(format!("delete failed: {e}"));
                    }
                }
                (vec![resp], Vec::new())
            }
            ControlMsg::FileDownloadRequest {
                remote_path,
                transfer_id,
            } => {
                let path = Path::new(&remote_path);
                let conflict = self.download_conflict;
                if path.is_dir() {
                    let mut first = Some(transfer_id);
                    let mut next_sub = self.next_dir_sub_id;
                    let mut alloc = || {
                        if let Some(id) = first.take() {
                            id
                        } else {
                            let id = next_sub;
                            next_sub += 1;
                            id
                        }
                    };
                    let out = self.enqueue_outgoing_path(
                        &mut alloc,
                        path,
                        String::new(),
                        FileTransferPurpose::DirectSave,
                        conflict,
                        false,
                    );
                    self.next_dir_sub_id = next_sub;
                    out
                } else {
                    self.start_outgoing_with_options(
                        transfer_id,
                        path,
                        None,
                        String::new(),
                        FileTransferPurpose::DirectSave,
                        conflict,
                        false,
                    )
                }
            }
            ControlMsg::FileTransferStart {
                id,
                name,
                total_bytes,
                dest_dir,
                purpose,
                conflict,
            } => self.on_incoming_start(id, name, total_bytes, dest_dir, purpose, conflict),
            ControlMsg::FileTransferChunk { id, offset, data } => {
                self.on_incoming_chunk(id, offset, data)
            }
            ControlMsg::FileTransferAck { id, next_offset } => {
                self.on_outgoing_ack(id, next_offset)
            }
            ControlMsg::FileTransferFinish { id, ok, error } => {
                let mut events = Vec::new();
                if let Some(out) = self.outgoing.remove(&id) {
                    if ok {
                        events.push(TransferEvent::Completed {
                            id,
                            name: out.name,
                            saved_path: None,
                            is_upload: out.is_upload,
                        });
                    } else {
                        events.push(TransferEvent::Failed {
                            id,
                            name: out.name,
                            error: error.clone().unwrap_or_else(|| "transfer failed".into()),
                            is_upload: out.is_upload,
                        });
                    }
                }
                if let Some(inc) = self.incoming.remove(&id) {
                    drop(inc.file);
                    if !ok {
                        let _ = fs::remove_file(&inc.final_path);
                        events.push(TransferEvent::Failed {
                            id,
                            name: inc.name,
                            error: error.unwrap_or_else(|| "sender aborted".into()),
                            is_upload: false,
                        });
                    }
                }
                self.download_dest_overrides.remove(&id);
                let (pumped_msgs, mut pumped_evs) = self.pump_pending_outgoing();
                events.append(&mut pumped_evs);
                (pumped_msgs, events)
            }
            ControlMsg::FileTransferCancel { id } => {
                let mut events = Vec::new();
                if let Some(out) = self.outgoing.remove(&id) {
                    events.push(TransferEvent::Failed {
                        id,
                        name: out.name,
                        error: "canceled by peer".into(),
                        is_upload: out.is_upload,
                    });
                }
                if let Some(inc) = self.incoming.remove(&id) {
                    drop(inc.file);
                    let _ = fs::remove_file(&inc.final_path);
                    events.push(TransferEvent::Failed {
                        id,
                        name: inc.name,
                        error: "canceled by peer".into(),
                        is_upload: false,
                    });
                }
                self.download_dest_overrides.remove(&id);
                let (pumped_msgs, mut pumped_evs) = self.pump_pending_outgoing();
                events.append(&mut pumped_evs);
                (pumped_msgs, events)
            }
            _ => (Vec::new(), Vec::new()),
        }
    }

    fn on_incoming_start(
        &mut self,
        id: u64,
        raw_name: String,
        total_bytes: u64,
        dest_dir: String,
        purpose: FileTransferPurpose,
        conflict: FileConflictPolicy,
    ) -> (Vec<ControlMsg>, Vec<TransferEvent>) {
        let (target_dir, rel_path, display_name) = match purpose {
            FileTransferPurpose::ClipboardStage { batch_id, .. } => {
                let safe_name = sanitize_filename(&raw_name);
                (
                    std::env::temp_dir()
                        .join("relaydesk-clip")
                        .join(format!("batch-{batch_id}")),
                    PathBuf::from(&safe_name),
                    safe_name,
                )
            }
            FileTransferPurpose::DirectSave => {
                let rel = sanitize_relative_path(&raw_name);
                let display = rel.to_string_lossy().replace('\\', "/");
                let base = if let Some(override_dir) = self.download_dest_overrides.remove(&id) {
                    override_dir
                } else if !dest_dir.trim().is_empty() && dest_dir != WINDOWS_DRIVES_VIRTUAL_PATH {
                    PathBuf::from(dest_dir)
                } else if let Some(default_dl) = &self.default_download_dir {
                    default_dl.clone()
                } else {
                    default_downloads_dir()
                };
                (base, rel, display)
            }
        };

        let candidate_path = target_dir.join(&rel_path);
        let parent_dir = candidate_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| target_dir.clone());
        let leaf_name = candidate_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "file.bin".to_string());

        if let Err(e) = fs::create_dir_all(&parent_dir) {
            let err = format!("cannot create {}: {e}", parent_dir.display());
            return (
                vec![ControlMsg::FileTransferFinish {
                    id,
                    ok: false,
                    error: Some(err.clone()),
                }],
                vec![TransferEvent::Failed {
                    id,
                    name: display_name,
                    error: err,
                    is_upload: false,
                }],
            );
        }

        let final_path = if candidate_path.exists() {
            match conflict {
                FileConflictPolicy::Rename => unique_dest_path(&parent_dir, &leaf_name),
                FileConflictPolicy::Overwrite => candidate_path,
                FileConflictPolicy::Skip => {
                    return (
                        vec![ControlMsg::FileTransferFinish {
                            id,
                            ok: true,
                            error: None,
                        }],
                        vec![TransferEvent::Completed {
                            id,
                            name: format!("{display_name} (skipped)"),
                            saved_path: Some(candidate_path),
                            is_upload: false,
                        }],
                    );
                }
            }
        } else {
            candidate_path
        };

        let file = match File::create(&final_path) {
            Ok(f) => f,
            Err(e) => {
                let err = format!("cannot create {}: {e}", final_path.display());
                return (
                    vec![ControlMsg::FileTransferFinish {
                        id,
                        ok: false,
                        error: Some(err.clone()),
                    }],
                    vec![TransferEvent::Failed {
                        id,
                        name: display_name,
                        error: err,
                        is_upload: false,
                    }],
                );
            }
        };

        if total_bytes == 0 {
            drop(file);
            let mut events = vec![TransferEvent::Completed {
                id,
                name: display_name,
                saved_path: Some(final_path.clone()),
                is_upload: false,
            }];
            if let Some(ready) = self.record_clipboard_stage(purpose, final_path) {
                events.push(TransferEvent::ClipboardFilesReady(ready));
            }
            return (
                vec![ControlMsg::FileTransferFinish {
                    id,
                    ok: true,
                    error: None,
                }],
                events,
            );
        }

        self.incoming.insert(
            id,
            IncomingTransfer {
                file,
                final_path,
                name: display_name.clone(),
                total_bytes,
                received_bytes: 0,
                purpose,
            },
        );
        (
            Vec::new(),
            vec![TransferEvent::Progress {
                id,
                name: display_name,
                done_bytes: 0,
                total_bytes,
                is_upload: false,
            }],
        )
    }

    fn on_incoming_chunk(
        &mut self,
        id: u64,
        offset: u64,
        data: Vec<u8>,
    ) -> (Vec<ControlMsg>, Vec<TransferEvent>) {
        let Some(inc) = self.incoming.get_mut(&id) else {
            return (Vec::new(), Vec::new());
        };
        if offset != inc.received_bytes {
            let err = format!(
                "out-of-order chunk: expected {}, got {}",
                inc.received_bytes, offset
            );
            let removed = self.incoming.remove(&id).unwrap();
            drop(removed.file);
            let _ = fs::remove_file(&removed.final_path);
            return (
                vec![ControlMsg::FileTransferFinish {
                    id,
                    ok: false,
                    error: Some(err.clone()),
                }],
                vec![TransferEvent::Failed {
                    id,
                    name: removed.name,
                    error: err,
                    is_upload: false,
                }],
            );
        }

        if let Err(e) = inc.file.write_all(&data) {
            let err = format!("disk write failed: {e}");
            let removed = self.incoming.remove(&id).unwrap();
            drop(removed.file);
            let _ = fs::remove_file(&removed.final_path);
            return (
                vec![ControlMsg::FileTransferFinish {
                    id,
                    ok: false,
                    error: Some(err.clone()),
                }],
                vec![TransferEvent::Failed {
                    id,
                    name: removed.name,
                    error: err,
                    is_upload: false,
                }],
            );
        }

        inc.received_bytes += data.len() as u64;
        let done = inc.received_bytes;
        let total = inc.total_bytes;
        let name = inc.name.clone();

        if done >= total {
            let mut finished = self.incoming.remove(&id).unwrap();
            let _ = finished.file.flush();
            drop(finished.file);
            let mut events = vec![
                TransferEvent::Progress {
                    id,
                    name: name.clone(),
                    done_bytes: total,
                    total_bytes: total,
                    is_upload: false,
                },
                TransferEvent::Completed {
                    id,
                    name,
                    saved_path: Some(finished.final_path.clone()),
                    is_upload: false,
                },
            ];
            if let Some(ready) = self.record_clipboard_stage(finished.purpose, finished.final_path) {
                events.push(TransferEvent::ClipboardFilesReady(ready));
            }
            (
                vec![ControlMsg::FileTransferFinish {
                    id,
                    ok: true,
                    error: None,
                }],
                events,
            )
        } else {
            (
                vec![ControlMsg::FileTransferAck {
                    id,
                    next_offset: done,
                }],
                vec![TransferEvent::Progress {
                    id,
                    name,
                    done_bytes: done,
                    total_bytes: total,
                    is_upload: false,
                }],
            )
        }
    }

    fn on_outgoing_ack(&mut self, id: u64, next_offset: u64) -> (Vec<ControlMsg>, Vec<TransferEvent>) {
        let Some(out) = self.outgoing.get_mut(&id) else {
            return (Vec::new(), Vec::new());
        };
        let progress = TransferEvent::Progress {
            id,
            name: out.name.clone(),
            done_bytes: next_offset.min(out.total_bytes),
            total_bytes: out.total_bytes,
            is_upload: out.is_upload,
        };
        if out.sent_bytes >= out.total_bytes {
            return (Vec::new(), vec![progress]);
        }
        let remaining = (out.total_bytes - out.sent_bytes) as usize;
        let mut buf = vec![0u8; FILE_CHUNK_SIZE.min(remaining)];
        match out.file.read(&mut buf) {
            Ok(n) if n > 0 => {
                buf.truncate(n);
                let offset = out.sent_bytes;
                out.sent_bytes += n as u64;
                (
                    vec![ControlMsg::FileTransferChunk { id, offset, data: buf }],
                    vec![progress],
                )
            }
            Ok(_) => (Vec::new(), vec![progress]),
            Err(e) => {
                let removed = self.outgoing.remove(&id).unwrap();
                let err = format!("read failed: {e}");
                (
                    vec![ControlMsg::FileTransferFinish {
                        id,
                        ok: false,
                        error: Some(err.clone()),
                    }],
                    vec![TransferEvent::Failed {
                        id,
                        name: removed.name,
                        error: err,
                        is_upload: removed.is_upload,
                    }],
                )
            }
        }
    }

    fn record_clipboard_stage(
        &mut self,
        purpose: FileTransferPurpose,
        path: PathBuf,
    ) -> Option<Vec<PathBuf>> {
        let FileTransferPurpose::ClipboardStage {
            batch_id,
            batch_total,
        } = purpose
        else {
            return None;
        };
        let entry = self
            .clipboard_batches
            .entry(batch_id)
            .or_insert_with(|| ClipboardBatch {
                expected: batch_total.max(1),
                staged_paths: Vec::new(),
            });
        entry.staged_paths.push(path);
        if entry.staged_paths.len() >= entry.expected as usize {
            self.clipboard_batches
                .remove(&batch_id)
                .map(|b| b.staged_paths)
        } else {
            None
        }
    }
}

/// Remove a file or directory, clearing any read-only permissions (common on Windows) on retry.
fn remove_path_clearing_readonly(target: &Path) -> std::io::Result<()> {
    if target.is_dir() {
        match fs::remove_dir_all(target) {
            Ok(()) => Ok(()),
            Err(_) => {
                clear_readonly_recursive(target);
                fs::remove_dir_all(target)
            }
        }
    } else {
        match fs::remove_file(target) {
            Ok(()) => Ok(()),
            Err(_) => {
                clear_readonly_file(target);
                fs::remove_file(target)
            }
        }
    }
}

fn clear_readonly_file(path: &Path) {
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
        }
    }
}

fn clear_readonly_recursive(dir: &Path) {
    clear_readonly_file(dir);
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                clear_readonly_recursive(&p);
            } else {
                clear_readonly_file(&p);
            }
        }
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn is_dir_writable(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let probe = dir.join(format!(".relaydesk_probe_{}", std::process::id()));
    match fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

pub fn default_browse_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Ok(home) = std::env::var("USERPROFILE") {
            let p = PathBuf::from(home);
            if p.is_dir() {
                return p;
            }
        }
        PathBuf::from(r"C:\")
    }
    #[cfg(target_os = "android")]
    {
        // Android 11-16 Scoped Storage: `/storage/emulated/0/Download` may exist (`is_dir()`)
        // yet deny direct POSIX `open(O_CREAT)` with EACCES. Verify actual writability before
        // picking it, falling back cleanly to the app's writable downloads directory.
        for candidate in [
            PathBuf::from("/storage/emulated/0/Download"),
            PathBuf::from("/storage/emulated/0"),
        ] {
            if is_dir_writable(&candidate) {
                return candidate;
            }
        }
        if let Some(dir) = crate::config::AppConfig::app_data_dir_override() {
            let dl = dir.join("downloads");
            let _ = std::fs::create_dir_all(&dl);
            if is_dir_writable(&dl) {
                return dl;
            }
            if is_dir_writable(&dir) {
                return dir;
            }
        }
        std::env::temp_dir()
    }
    #[cfg(not(any(target_os = "windows", target_os = "android")))]
    {
        if let Ok(home) = std::env::var("HOME") {
            let p = PathBuf::from(home);
            if p.is_dir() {
                return p;
            }
        }
        PathBuf::from("/")
    }
}

pub fn default_downloads_dir() -> PathBuf {
    #[cfg(target_os = "android")]
    {
        default_browse_dir()
    }
    #[cfg(not(target_os = "android"))]
    {
        let dl = default_browse_dir().join("Downloads");
        if dl.is_dir() {
            dl
        } else {
            default_browse_dir()
        }
    }
}

pub fn list_directory(raw_path: &str) -> ControlMsg {
    let trimmed = raw_path.trim();
    #[cfg(target_os = "windows")]
    if trimmed == WINDOWS_DRIVES_VIRTUAL_PATH {
        let mut entries = Vec::new();
        for letter in b'A'..=b'Z' {
            let root = format!("{}:\\", letter as char);
            if Path::new(&root).exists() {
                entries.push(FileEntry {
                    name: root.clone(),
                    path: root,
                    is_dir: true,
                    size: 0,
                    modified_unix: 0,
                });
            }
        }
        return ControlMsg::FileListResponse {
            path: WINDOWS_DRIVES_VIRTUAL_PATH.to_string(),
            parent: None,
            entries,
            error: None,
        };
    }

    let dir = if trimmed.is_empty() {
        default_browse_dir()
    } else {
        PathBuf::from(trimmed)
    };

    let parent = match dir.parent() {
        Some(p) if p != dir => Some(p.to_string_lossy().to_string()),
        _ => {
            #[cfg(target_os = "windows")]
            {
                Some(WINDOWS_DRIVES_VIRTUAL_PATH.to_string())
            }
            #[cfg(not(target_os = "windows"))]
            {
                None
            }
        }
    };

    match read_dir_entries(&dir) {
        Ok(entries) => ControlMsg::FileListResponse {
            path: dir.to_string_lossy().to_string(),
            parent,
            entries,
            error: None,
        },
        Err(e) => ControlMsg::FileListResponse {
            path: dir.to_string_lossy().to_string(),
            parent,
            entries: Vec::new(),
            error: Some(e.to_string()),
        },
    }
}

fn read_dir_entries(dir: &Path) -> Result<Vec<FileEntry>> {
    let mut entries = Vec::new();
    let rd = fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))?;
    for item in rd.flatten() {
        let path = item.path();
        let name = item.file_name().to_string_lossy().to_string();
        let meta = match item.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let modified_unix = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        entries.push(FileEntry {
            name,
            path: path.to_string_lossy().to_string(),
            is_dir: meta.is_dir(),
            size: if meta.is_dir() { 0 } else { meta.len() },
            modified_unix,
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    Ok(entries)
}

/// Strip directory components so a malicious or cross-OS filename cannot escape `dest_dir`.
pub fn sanitize_filename(raw: &str) -> String {
    let candidate = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("file.bin")
        .trim();
    if candidate.is_empty() || candidate == "." || candidate == ".." {
        "file.bin".to_string()
    } else {
        candidate.to_string()
    }
}

/// Sanitize a relative subpath (e.g. `folder/sub/file.txt`), removing root prefixes, drive letters,
/// and `..` traversal components so directory transfers stay strictly inside `dest_dir`.
pub fn sanitize_relative_path(raw: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for seg in raw.split(['/', '\\']) {
        let s = seg.trim();
        if s.is_empty() || s == "." || s == ".." {
            continue;
        }
        // Reject Windows drive letter segments like `C:`.
        if s.len() == 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':' {
            continue;
        }
        out.push(s);
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("file.bin")
    } else {
        out
    }
}

fn collect_dir_recursive(
    dir: &Path,
    rel_prefix: &str,
    files: &mut Vec<(PathBuf, String)>,
    empty_dirs: &mut Vec<String>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    let mut has_child = false;
    for item in entries {
        let path = item.path();
        let name = item.file_name().to_string_lossy().to_string();
        let child_rel = format!("{rel_prefix}/{name}");
        let Ok(meta) = item.metadata() else {
            continue;
        };
        has_child = true;
        if meta.is_dir() {
            collect_dir_recursive(&path, &child_rel, files, empty_dirs);
        } else if meta.is_file() {
            files.push((path, child_rel));
        }
    }
    if !has_child {
        empty_dirs.push(rel_prefix.to_string());
    }
}

fn unique_dest_path(dir: &Path, name: &str) -> PathBuf {
    let initial = dir.join(name);
    if !initial.exists() {
        return initial;
    }
    let stem = Path::new(name)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| name.to_string());
    let ext = Path::new(name)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    for i in 1..1000 {
        let candidate = dir.join(format!("{stem} ({i}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    initial
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn chunked_transfer_and_clipboard_batch_roundtrip() {
        let root = std::env::temp_dir().join(format!("relaydesk-ft-test-{}", uuid::Uuid::new_v4()));
        let src_dir = root.join("src");
        let dst_dir = root.join("dst");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();

        // Create a 200 KiB file (> 3 chunks of 64 KiB) to verify stop-and-wait ACK pacing.
        let src_file = src_dir.join("payload.bin");
        let payload: Vec<u8> = (0..(200 * 1024)).map(|i| (i % 251) as u8).collect();
        fs::write(&src_file, &payload).unwrap();

        let mut sender = FileTransferEngine::new();
        let mut receiver = FileTransferEngine::new();

        let (msgs, _) = sender.start_outgoing(
            1,
            &src_file,
            dst_dir.to_string_lossy().to_string(),
            FileTransferPurpose::DirectSave,
            true,
        );
        let mut to_recv: VecDeque<ControlMsg> = msgs.into();
        let mut to_send: VecDeque<ControlMsg> = VecDeque::new();
        let mut saved: Option<PathBuf> = None;

        for _ in 0..64 {
            while let Some(m) = to_recv.pop_front() {
                let (replies, evs) = receiver.handle_message(m);
                for ev in evs {
                    if let TransferEvent::Completed { saved_path, .. } = ev {
                        saved = saved_path;
                    }
                }
                to_send.extend(replies);
            }
            while let Some(m) = to_send.pop_front() {
                let (replies, _) = sender.handle_message(m);
                to_recv.extend(replies);
            }
            if to_recv.is_empty() && to_send.is_empty() {
                break;
            }
        }

        let saved_path = saved.expect("receiver should complete upload");
        assert_eq!(fs::read(&saved_path).unwrap(), payload);

        // Verify ClipboardStage 2-file batch fires ClipboardFilesReady once both arrive.
        let f1 = src_dir.join("a.txt");
        let f2 = src_dir.join("b.txt");
        fs::write(&f1, b"alpha").unwrap();
        fs::write(&f2, b"beta").unwrap();
        let batch_id = 4242;
        let (m1, _) = sender.start_outgoing(
            10,
            &f1,
            String::new(),
            FileTransferPurpose::ClipboardStage {
                batch_id,
                batch_total: 2,
            },
            true,
        );
        let (m2, _) = sender.start_outgoing(
            11,
            &f2,
            String::new(),
            FileTransferPurpose::ClipboardStage {
                batch_id,
                batch_total: 2,
            },
            true,
        );
        to_recv.extend(m1);
        to_recv.extend(m2);
        let mut staged_ready: Option<Vec<PathBuf>> = None;
        for _ in 0..32 {
            while let Some(m) = to_recv.pop_front() {
                let (replies, evs) = receiver.handle_message(m);
                for ev in evs {
                    if let TransferEvent::ClipboardFilesReady(paths) = ev {
                        staged_ready = Some(paths);
                    }
                }
                to_send.extend(replies);
            }
            while let Some(m) = to_send.pop_front() {
                let (replies, _) = sender.handle_message(m);
                to_recv.extend(replies);
            }
            if to_recv.is_empty() && to_send.is_empty() {
                break;
            }
        }
        let staged = staged_ready.expect("ClipboardFilesReady should fire after 2 files");
        assert_eq!(staged.len(), 2);
        assert_eq!(fs::read(&staged[0]).unwrap(), b"alpha");
        assert_eq!(fs::read(&staged[1]).unwrap(), b"beta");

        // Verify path traversal sanitization & directory listing.
        assert_eq!(sanitize_filename("../../evil.exe"), "evil.exe");
        assert_eq!(sanitize_filename(r"C:\secret\doc.pdf"), "doc.pdf");
        let list = list_directory(&src_dir.to_string_lossy());
        match list {
            ControlMsg::FileListResponse { entries, error, .. } => {
                assert!(error.is_none());
                assert_eq!(entries.len(), 3);
            }
            other => panic!("unexpected: {other:?}"),
        }

        for p in staged {
            let _ = fs::remove_file(p);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn recursive_folder_conflict_policies_and_rename() {
        assert_eq!(
            sanitize_relative_path("../../proj/src/../main.rs"),
            PathBuf::from("proj/src/main.rs")
        );
        assert_eq!(
            sanitize_relative_path(r"C:\work\dir\a.txt"),
            PathBuf::from("work/dir/a.txt")
        );

        let root = std::env::temp_dir().join(format!("relaydesk-ft-dir-{}", uuid::Uuid::new_v4()));
        let src_tree = root.join("myproj");
        let dst_dir = root.join("dst");
        fs::create_dir_all(src_tree.join("nested")).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();
        fs::write(src_tree.join("readme.txt"), b"v1").unwrap();
        fs::write(src_tree.join("nested/data.bin"), b"0123456789").unwrap();

        let mut sender = FileTransferEngine::new();
        let mut receiver = FileTransferEngine::new();
        let mut next_id = 1u64;
        let mut alloc = || {
            let id = next_id;
            next_id += 1;
            id
        };

        // 1. Recursive folder upload preserves nested tree.
        let (msgs, _) = sender.enqueue_outgoing_path(
            &mut alloc,
            &src_tree,
            dst_dir.to_string_lossy().to_string(),
            FileTransferPurpose::DirectSave,
            FileConflictPolicy::Overwrite,
            true,
        );
        let mut to_recv: VecDeque<ControlMsg> = msgs.into();
        let mut to_send: VecDeque<ControlMsg> = VecDeque::new();
        for _ in 0..32 {
            while let Some(m) = to_recv.pop_front() {
                let (replies, _) = receiver.handle_message(m);
                to_send.extend(replies);
            }
            while let Some(m) = to_send.pop_front() {
                let (replies, _) = sender.handle_message(m);
                to_recv.extend(replies);
            }
            if to_recv.is_empty() && to_send.is_empty() {
                break;
            }
        }
        assert_eq!(fs::read(dst_dir.join("myproj/readme.txt")).unwrap(), b"v1");
        assert_eq!(
            fs::read(dst_dir.join("myproj/nested/data.bin")).unwrap(),
            b"0123456789"
        );

        // 2. Skip policy preserves existing content; Overwrite replaces it.
        fs::write(src_tree.join("readme.txt"), b"v2").unwrap();
        let (skip_msgs, _) = sender.start_outgoing_with_options(
            alloc(),
            &src_tree.join("readme.txt"),
            Some("myproj/readme.txt".into()),
            dst_dir.to_string_lossy().to_string(),
            FileTransferPurpose::DirectSave,
            FileConflictPolicy::Skip,
            true,
        );
        for m in skip_msgs {
            let _ = receiver.handle_message(m);
        }
        assert_eq!(fs::read(dst_dir.join("myproj/readme.txt")).unwrap(), b"v1");

        let (ow_msgs, _) = sender.start_outgoing_with_options(
            alloc(),
            &src_tree.join("readme.txt"),
            Some("myproj/readme.txt".into()),
            dst_dir.to_string_lossy().to_string(),
            FileTransferPurpose::DirectSave,
            FileConflictPolicy::Overwrite,
            true,
        );
        for m in ow_msgs {
            let _ = receiver.handle_message(m);
        }
        assert_eq!(fs::read(dst_dir.join("myproj/readme.txt")).unwrap(), b"v2");

        // 3. Remote rename works and returns refreshed listing.
        let old_p = dst_dir.join("myproj/readme.txt");
        let new_p = dst_dir.join("myproj/README.md");
        let (replies, _) = receiver.handle_message(ControlMsg::FileRenameRequest {
            old_path: old_p.to_string_lossy().to_string(),
            new_path: new_p.to_string_lossy().to_string(),
        });
        assert!(!old_p.exists() && new_p.exists());
        assert!(matches!(
            replies.first(),
            Some(ControlMsg::FileListResponse { error: None, .. })
        ));

        // 4. Remote delete removes regular files and read-only files/directories cleanly.
        let mut perms = fs::metadata(&new_p).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&new_p, perms).unwrap();
        let (del_replies, _) = receiver.handle_message(ControlMsg::FileDeleteRequest {
            path: new_p.to_string_lossy().to_string(),
        });
        assert!(!new_p.exists(), "read-only file should be deleted");
        assert!(matches!(
            del_replies.first(),
            Some(ControlMsg::FileListResponse { error: None, .. })
        ));

        let _ = fs::remove_dir_all(&root);
    }
}
