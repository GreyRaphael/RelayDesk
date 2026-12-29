mod fs_ops;
#[cfg(test)]
mod tests;

pub use fs_ops::{
    WINDOWS_DRIVES_VIRTUAL_PATH, default_browse_dir, default_downloads_dir,
    is_windows_drive_root_or_virtual, list_directory, sanitize_filename, sanitize_relative_path,
};
use fs_ops::{
    collect_dir_recursive, commit_part_file, is_directory_or_dir_link, is_under_virtual_drives,
    make_part_path, protected_drives_error_response, remove_path_clearing_readonly,
    resolve_confined_dest_dir, unique_dest_path, verify_existing_ancestor_within,
};

use relaydesk_proto::{ControlMsg, FileConflictPolicy, FileTransferPurpose};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static CLIPBOARD_BATCH_SEQ: AtomicU64 = AtomicU64::new(1);

/// Generate a collision-free clipboard staging batch identifier combining wall-clock time
/// with a monotonic per-process counter.
pub fn next_clipboard_batch_id() -> u64 {
    let seq = CLIPBOARD_BATCH_SEQ.fetch_add(1, Ordering::Relaxed);
    (crate::now_ms() << 16) ^ seq
}

/// Paced 64 KiB chunk size so file transfers never starve interactive mouse/keyboard input.
pub const FILE_CHUNK_SIZE: usize = 64 * 1024;
/// Maximum concurrent outgoing file streams so large folder transfers stay responsive.
const MAX_CONCURRENT_OUTGOING: usize = 2;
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
    part_path: PathBuf,
    final_path: PathBuf,
    name: String,
    total_bytes: u64,
    received_bytes: u64,
    purpose: FileTransferPurpose,
    conflict: FileConflictPolicy,
}

struct ClipboardBatch {
    expected: u32,
    received: u32,
    aborted: bool,
    stage_dir: PathBuf,
    staged_paths: Vec<PathBuf>,
}

fn make_clipboard_batch_dir(batch_id: u64) -> PathBuf {
    std::env::temp_dir()
        .join("relaydesk-clip")
        .join(format!("batch-{batch_id}-{}", uuid::Uuid::new_v4()))
}

fn failed_start_msgs(
    id: u64,
    name: String,
    dest_dir: String,
    purpose: FileTransferPurpose,
    conflict: FileConflictPolicy,
    err: String,
) -> Vec<ControlMsg> {
    let mut msgs = Vec::with_capacity(2);
    if matches!(purpose, FileTransferPurpose::ClipboardStage { .. }) {
        // Wire-compatible batch-abort hint: let the receiver learn `purpose.batch_id` via
        // `FileTransferStart` so the immediately following `Finish(ok:false)` cleans up the
        // entire staged clipboard batch even when opening the source file failed pre-start.
        msgs.push(ControlMsg::FileTransferStart {
            id,
            name,
            total_bytes: 1,
            dest_dir,
            purpose,
            conflict,
        });
    }
    msgs.push(ControlMsg::FileTransferFinish {
        id,
        ok: false,
        error: Some(err),
    });
    msgs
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
    /// Display names for viewer-initiated downloads awaiting the peer's `FileTransferStart`.
    download_pending_names: HashMap<u64, String>,
    /// Default local directory used for incoming `DirectSave` files when `dest_dir` is empty.
    default_download_dir: Option<PathBuf>,
    /// When `true` (viewer side), incoming `DirectSave` transfers are strictly anchored within
    /// the registered download destination or `default_download_dir` (falling back to
    /// `default_downloads_dir()`), blocking remote writes to arbitrary external paths.
    confine_incoming_direct_save: bool,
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
            download_pending_names: HashMap::new(),
            default_download_dir: None,
            confine_incoming_direct_save: false,
            next_dir_sub_id: 100_000_000,
            clipboard_batches: HashMap::new(),
        }
    }

    /// Create a viewer-side engine that anchors all incoming `DirectSave` transfers strictly
    /// within `default_download_dir` (or `default_downloads_dir()`), while keeping
    /// `ClipboardStage` transfers in their dedicated per-batch temp directory.
    pub fn new_viewer() -> Self {
        let mut engine = Self::new();
        engine.confine_incoming_direct_save = true;
        engine
    }

    /// Create a viewer-side engine anchored to an explicit `default_download_dir`.
    pub fn new_viewer_with_download_dir(default_download_dir: PathBuf) -> Self {
        let mut engine = Self::new();
        engine.default_download_dir = Some(default_download_dir);
        engine.confine_incoming_direct_save = true;
        engine
    }

    /// Record where a viewer-initiated download (`transfer_id`) should be saved locally.
    pub fn register_download_dest(&mut self, transfer_id: u64, dest_dir: PathBuf) {
        self.default_download_dir = Some(dest_dir.clone());
        self.download_dest_overrides.insert(transfer_id, dest_dir);
    }

    /// Record destination directory and display name for a viewer-initiated download so
    /// canceling before `FileTransferStart` still emits `TransferEvent::Failed`.
    pub fn register_download_dest_with_name(
        &mut self,
        transfer_id: u64,
        dest_dir: PathBuf,
        name: String,
    ) {
        self.register_download_dest(transfer_id, dest_dir);
        self.download_pending_names.insert(transfer_id, name);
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
            failed_start_msgs(id, name.clone(), dest_dir, purpose, conflict, err.clone()),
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
                    failed_start_msgs(id, name.clone(), dest_dir, purpose, conflict, err.clone()),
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
                    failed_start_msgs(id, name.clone(), dest_dir, purpose, conflict, err.clone()),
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
                    failed_start_msgs(id, name.clone(), dest_dir, purpose, conflict, err.clone()),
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
            Ok(_) => {
                let err = "unexpected EOF: file truncated during transfer".to_string();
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

    /// Cancel an active or queued transfer locally, clean up any `.part` temp file (never
    /// touching a pre-existing destination file), emit `TransferEvent::Failed` for the canceled
    /// item, and immediately pump `pending_outgoing`.
    pub fn cancel_and_pump(&mut self, id: u64) -> (Vec<ControlMsg>, Vec<TransferEvent>) {
        let mut evs = Vec::new();
        if let Some((name, is_upload)) = self.cancel_inner(id) {
            evs.push(TransferEvent::Failed {
                id,
                name,
                error: "canceled".into(),
                is_upload,
            });
        }
        let mut msgs = vec![ControlMsg::FileTransferCancel { id }];
        let (pumped_msgs, pumped_evs) = self.pump_pending_outgoing();
        msgs.extend(pumped_msgs);
        evs.extend(pumped_evs);
        (msgs, evs)
    }

    fn cancel_inner(&mut self, id: u64) -> Option<(String, bool)> {
        let mut meta: Option<(String, bool)> = None;
        if let Some(out) = self.outgoing.remove(&id) {
            meta = Some((out.name, out.is_upload));
        }
        if let Some(pos) = self.pending_outgoing.iter().position(|p| p.id == id)
            && let Some(removed) = self.pending_outgoing.remove(pos) {
                meta.get_or_insert((removed.remote_name, removed.is_upload));
            }
        let _ = self.download_dest_overrides.remove(&id);
        let pending_dl_name = self.download_pending_names.remove(&id);
        if let Some(inc) = self.incoming.remove(&id) {
            drop(inc.file);
            let _ = fs::remove_file(&inc.part_path);
            self.abort_clipboard_stage(inc.purpose);
            meta.get_or_insert((inc.name, false));
        } else if let Some(name) = pending_dl_name {
            meta.get_or_insert((name, false));
        }
        meta
    }

    /// Process any file-browser or file-transfer `ControlMsg`, returning messages to send
    /// back over `ctrl` and local UI/clipboard events.
    pub fn handle_message(&mut self, msg: ControlMsg) -> (Vec<ControlMsg>, Vec<TransferEvent>) {
        match msg {
            ControlMsg::FileListRequest { path } => (vec![list_directory(&path)], Vec::new()),
            ControlMsg::FileMkdirRequest { path } => {
                if is_protected_remote_path(&path) {
                    return (
                        vec![protected_drives_error_response(
                            &path,
                            "mkdir refused: cannot create directory at drive root or virtual path",
                        )],
                        Vec::new(),
                    );
                }
                let target = PathBuf::from(&path);
                let err = fs::create_dir_all(&target)
                    .err()
                    .map(|e| format!("mkdir failed: {e}"));
                (vec![list_parent_with_error(&target, err)], Vec::new())
            }
            ControlMsg::FileRenameRequest { old_path, new_path } => {
                if is_protected_remote_path(&old_path) {
                    return (
                        vec![protected_drives_error_response(
                            &old_path,
                            "rename refused: cannot rename drive root or virtual path",
                        )],
                        Vec::new(),
                    );
                }
                let src = PathBuf::from(&old_path);
                let err = if is_protected_remote_path(&new_path) {
                    Some("rename refused: destination cannot be a drive root or virtual path".into())
                } else {
                    fs::rename(&src, Path::new(&new_path))
                        .err()
                        .map(|e| format!("rename failed: {e}"))
                };
                (vec![list_parent_with_error(&src, err)], Vec::new())
            }
            ControlMsg::FileDeleteRequest { path } => {
                if is_protected_remote_path(&path) {
                    return (
                        vec![protected_drives_error_response(
                            &path,
                            "delete refused: cannot delete drive root or virtual path",
                        )],
                        Vec::new(),
                    );
                }
                let target = PathBuf::from(&path);
                let err = remove_path_clearing_readonly(&target)
                    .err()
                    .map(|e| format!("delete failed: {e}"));
                (vec![list_parent_with_error(&target, err)], Vec::new())
            }
            ControlMsg::FileDownloadRequest {
                remote_path,
                transfer_id,
                conflict,
            } => {
                if is_protected_remote_path(&remote_path) {
                    let err = "download refused: cannot download drive root or virtual path"
                        .to_string();
                    return (
                        vec![ControlMsg::FileTransferFinish {
                            id: transfer_id,
                            ok: false,
                            error: Some(err.clone()),
                        }],
                        vec![TransferEvent::Failed {
                            id: transfer_id,
                            name: remote_path,
                            error: err,
                            is_upload: false,
                        }],
                    );
                }
                let path = Path::new(&remote_path);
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
                let mut emitted_for_id = false;
                if let Some(out) = self.outgoing.remove(&id) {
                    emitted_for_id = true;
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
                    emitted_for_id = true;
                    drop(inc.file);
                    if !ok {
                        let _ = fs::remove_file(&inc.part_path);
                        self.abort_clipboard_stage(inc.purpose);
                        events.push(TransferEvent::Failed {
                            id,
                            name: inc.name,
                            error: error.clone().unwrap_or_else(|| "sender aborted".into()),
                            is_upload: false,
                        });
                    }
                }
                self.download_dest_overrides.remove(&id);
                if let Some(name) = self.download_pending_names.remove(&id)
                    && !emitted_for_id
                {
                    if ok {
                        events.push(TransferEvent::Completed {
                            id,
                            name,
                            saved_path: None,
                            is_upload: false,
                        });
                    } else {
                        events.push(TransferEvent::Failed {
                            id,
                            name,
                            error: error.unwrap_or_else(|| "transfer failed".into()),
                            is_upload: false,
                        });
                    }
                }
                let (pumped_msgs, mut pumped_evs) = self.pump_pending_outgoing();
                events.append(&mut pumped_evs);
                (pumped_msgs, events)
            }
            ControlMsg::FileTransferCancel { id } => {
                let mut events = Vec::new();
                let mut emitted_for_id = false;
                if let Some(out) = self.outgoing.remove(&id) {
                    emitted_for_id = true;
                    events.push(TransferEvent::Failed {
                        id,
                        name: out.name,
                        error: "canceled by peer".into(),
                        is_upload: out.is_upload,
                    });
                }
                if let Some(pos) = self.pending_outgoing.iter().position(|p| p.id == id)
                    && let Some(pend) = self.pending_outgoing.remove(pos)
                {
                    emitted_for_id = true;
                    events.push(TransferEvent::Failed {
                        id,
                        name: pend.remote_name,
                        error: "canceled by peer".into(),
                        is_upload: pend.is_upload,
                    });
                }
                if let Some(inc) = self.incoming.remove(&id) {
                    emitted_for_id = true;
                    drop(inc.file);
                    let _ = fs::remove_file(&inc.part_path);
                    self.abort_clipboard_stage(inc.purpose);
                    events.push(TransferEvent::Failed {
                        id,
                        name: inc.name,
                        error: "canceled by peer".into(),
                        is_upload: false,
                    });
                }
                self.download_dest_overrides.remove(&id);
                if let Some(name) = self.download_pending_names.remove(&id)
                    && !emitted_for_id
                {
                    events.push(TransferEvent::Failed {
                        id,
                        name,
                        error: "canceled by peer".into(),
                        is_upload: false,
                    });
                }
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
        let mut confined_anchor: Option<PathBuf> = None;
        let (target_dir, rel_path, display_name) = match purpose {
            FileTransferPurpose::ClipboardStage {
                batch_id,
                batch_total,
            } => {
                let safe_name = sanitize_filename(&raw_name);
                if self
                    .clipboard_batches
                    .get(&batch_id)
                    .is_some_and(|b| b.aborted)
                {
                    self.abort_clipboard_stage(purpose);
                    let err = "clipboard batch aborted".to_string();
                    return (
                        vec![ControlMsg::FileTransferFinish {
                            id,
                            ok: false,
                            error: Some(err.clone()),
                        }],
                        vec![TransferEvent::Failed {
                            id,
                            name: safe_name,
                            error: err,
                            is_upload: false,
                        }],
                    );
                }
                let stage_dir = self
                    .clipboard_batches
                    .entry(batch_id)
                    .or_insert_with(|| ClipboardBatch {
                        expected: batch_total.max(1),
                        received: 0,
                        aborted: false,
                        stage_dir: make_clipboard_batch_dir(batch_id),
                        staged_paths: Vec::new(),
                    })
                    .stage_dir
                    .clone();
                (stage_dir, PathBuf::from(&safe_name), safe_name)
            }
            FileTransferPurpose::DirectSave => {
                let rel = sanitize_relative_path(&raw_name);
                let display = rel.to_string_lossy().replace('\\', "/");
                let base = if self.confine_incoming_direct_save {
                    let anchor = if let Some(override_dir) = self.download_dest_overrides.remove(&id)
                    {
                        self.download_pending_names.remove(&id);
                        override_dir
                    } else if let Some(default_dl) = &self.default_download_dir {
                        default_dl.clone()
                    } else {
                        default_downloads_dir()
                    };
                    match resolve_confined_dest_dir(&anchor, &dest_dir) {
                        Ok(dir) => {
                            confined_anchor = Some(anchor);
                            dir
                        }
                        Err(err) => {
                            tracing::warn!(
                                transfer_id = id,
                                dest_dir = %dest_dir,
                                anchor = %anchor.display(),
                                "rejecting viewer DirectSave targeting external path"
                            );
                            return (
                                vec![ControlMsg::FileTransferFinish {
                                    id,
                                    ok: false,
                                    error: Some(err.clone()),
                                }],
                                vec![TransferEvent::Failed {
                                    id,
                                    name: display,
                                    error: err,
                                    is_upload: false,
                                }],
                            );
                        }
                    }
                } else if let Some(override_dir) = self.download_dest_overrides.remove(&id) {
                    self.download_pending_names.remove(&id);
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

        if let Some(anchor) = &confined_anchor
            && let Err(err) = verify_existing_ancestor_within(anchor, &parent_dir)
        {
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

        if let Err(e) = fs::create_dir_all(&parent_dir) {
            self.abort_clipboard_stage(purpose);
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

        if conflict == FileConflictPolicy::Overwrite && is_directory_or_dir_link(&candidate_path)
        {
            self.abort_clipboard_stage(purpose);
            let err = format!("cannot overwrite directory {}", candidate_path.display());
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

        // Always write incoming bytes to a sibling `.part` temp file and atomically rename on
        // completion so canceling, errors, or disconnects never truncate or delete existing files.
        let part_path = make_part_path(&parent_dir, id);
        let file = match File::create(&part_path) {
            Ok(f) => f,
            Err(e) => {
                self.abort_clipboard_stage(purpose);
                let err = format!("cannot create temp file {}: {e}", part_path.display());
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
            let committed_path = match commit_part_file(&part_path, &final_path, conflict) {
                Ok(p) => p,
                Err(e) => {
                    let _ = fs::remove_file(&part_path);
                    self.abort_clipboard_stage(purpose);
                    let err = format!("cannot finalize {}: {e}", final_path.display());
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
            let mut events = vec![TransferEvent::Completed {
                id,
                name: display_name,
                saved_path: Some(committed_path.clone()),
                is_upload: false,
            }];
            if let Some(ready) = self.record_clipboard_stage(purpose, committed_path) {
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

        if let Some(prev) = self.incoming.insert(
            id,
            IncomingTransfer {
                file,
                part_path,
                final_path,
                name: display_name.clone(),
                total_bytes,
                received_bytes: 0,
                purpose,
                conflict,
            },
        ) {
            drop(prev.file);
            let _ = fs::remove_file(&prev.part_path);
            self.abort_clipboard_stage(prev.purpose);
        }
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
            let _ = fs::remove_file(&removed.part_path);
            self.abort_clipboard_stage(removed.purpose);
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
            let _ = fs::remove_file(&removed.part_path);
            self.abort_clipboard_stage(removed.purpose);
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
            if let Err(e) = finished.file.flush() {
                drop(finished.file);
                let _ = fs::remove_file(&finished.part_path);
                self.abort_clipboard_stage(finished.purpose);
                let err = format!("disk flush failed: {e}");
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
                        is_upload: false,
                    }],
                );
            }
            drop(finished.file);
            let committed_path = match commit_part_file(
                &finished.part_path,
                &finished.final_path,
                finished.conflict,
            ) {
                Ok(p) => p,
                Err(e) => {
                    let _ = fs::remove_file(&finished.part_path);
                    self.abort_clipboard_stage(finished.purpose);
                    let err = format!("cannot finalize {}: {e}", finished.final_path.display());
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
                            is_upload: false,
                        }],
                    );
                }
            };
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
                    saved_path: Some(committed_path.clone()),
                    is_upload: false,
                },
            ];
            if let Some(ready) = self.record_clipboard_stage(finished.purpose, committed_path) {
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
            Ok(_) => {
                let removed = self.outgoing.remove(&id).unwrap();
                let err = "unexpected EOF: file truncated during transfer".to_string();
                let mut msgs = vec![ControlMsg::FileTransferFinish {
                    id,
                    ok: false,
                    error: Some(err.clone()),
                }];
                let mut evs = vec![
                    progress,
                    TransferEvent::Failed {
                        id,
                        name: removed.name,
                        error: err,
                        is_upload: removed.is_upload,
                    },
                ];
                let (pumped_msgs, pumped_evs) = self.pump_pending_outgoing();
                msgs.extend(pumped_msgs);
                evs.extend(pumped_evs);
                (msgs, evs)
            }
            Err(e) => {
                let removed = self.outgoing.remove(&id).unwrap();
                let err = format!("read failed: {e}");
                let mut msgs = vec![ControlMsg::FileTransferFinish {
                    id,
                    ok: false,
                    error: Some(err.clone()),
                }];
                let mut evs = vec![TransferEvent::Failed {
                    id,
                    name: removed.name,
                    error: err,
                    is_upload: removed.is_upload,
                }];
                let (pumped_msgs, pumped_evs) = self.pump_pending_outgoing();
                msgs.extend(pumped_msgs);
                evs.extend(pumped_evs);
                (msgs, evs)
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
                received: 0,
                aborted: false,
                stage_dir: path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| make_clipboard_batch_dir(batch_id)),
                staged_paths: Vec::new(),
            });
        entry.received = entry.received.saturating_add(1);
        if entry.aborted {
            let _ = fs::remove_file(&path);
            let _ = fs::remove_dir(&entry.stage_dir);
            if entry.received >= entry.expected {
                self.clipboard_batches.remove(&batch_id);
            }
            return None;
        }
        entry.staged_paths.push(path);
        if entry.received >= entry.expected {
            self.clipboard_batches
                .remove(&batch_id)
                .map(|b| b.staged_paths)
        } else {
            None
        }
    }

    fn abort_clipboard_stage(&mut self, purpose: FileTransferPurpose) {
        let FileTransferPurpose::ClipboardStage {
            batch_id,
            batch_total,
        } = purpose
        else {
            return;
        };
        let expected = batch_total.max(1);
        let entry = self
            .clipboard_batches
            .entry(batch_id)
            .or_insert_with(|| ClipboardBatch {
                expected,
                received: 0,
                aborted: true,
                stage_dir: make_clipboard_batch_dir(batch_id),
                staged_paths: Vec::new(),
            });
        entry.aborted = true;
        entry.received = entry.received.saturating_add(1);
        for staged in entry.staged_paths.drain(..) {
            let _ = fs::remove_file(&staged);
            if let Some(parent) = staged.parent() {
                let _ = fs::remove_dir(parent);
            }
        }
        let _ = fs::remove_dir(&entry.stage_dir);
        if entry.received >= entry.expected {
            self.clipboard_batches.remove(&batch_id);
        }
    }
}

impl Drop for FileTransferEngine {
    fn drop(&mut self) {
        for (_, inc) in self.incoming.drain() {
            drop(inc.file);
            let _ = fs::remove_file(&inc.part_path);
            if let FileTransferPurpose::ClipboardStage { .. } = inc.purpose
                && let Some(parent) = inc.part_path.parent()
            {
                let _ = fs::remove_dir(parent);
            }
        }
        for (_, batch) in self.clipboard_batches.drain() {
            for staged in batch.staged_paths {
                let _ = fs::remove_file(&staged);
                if let Some(parent) = staged.parent() {
                    let _ = fs::remove_dir(parent);
                }
            }
            let _ = fs::remove_dir(&batch.stage_dir);
        }
    }
}

fn is_protected_remote_path(path: &str) -> bool {
    path.trim().is_empty()
        || is_windows_drive_root_or_virtual(path)
        || is_under_virtual_drives(path)
}

fn list_parent_with_error(path: &Path, err: Option<String>) -> ControlMsg {
    let parent = path
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut resp = list_directory(&parent);
    if let Some(msg) = err
        && let ControlMsg::FileListResponse { error, .. } = &mut resp
    {
        *error = Some(msg);
    }
    resp
}

