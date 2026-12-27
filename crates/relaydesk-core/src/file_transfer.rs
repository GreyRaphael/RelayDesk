use anyhow::{Context, Result};
use relaydesk_proto::{ControlMsg, FileConflictPolicy, FileEntry, FileTransferPurpose};
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

static PART_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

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
    staged_paths: Vec<PathBuf>,
}

fn clipboard_batch_dir(batch_id: u64) -> PathBuf {
    std::env::temp_dir()
        .join("relaydesk-clip")
        .join(format!("batch-{batch_id}"))
}

fn has_zero_normalized_depth(rest: &str) -> bool {
    let mut depth: usize = 0;
    for seg in rest.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => depth = depth.saturating_sub(1),
            _ => depth += 1,
        }
    }
    depth == 0
}

/// Returns `true` for the synthetic Windows drives listing path (`"__drives__"`) or a filesystem
/// root such as `"C:"`, `"C:\\"`, `"D:/"`, `"C:\\foo\\.."`, `"\\\\?\\C:\\"`, `"/"`, `"\\"`, or
/// `"/tmp/.."`.
pub fn is_windows_drive_root_or_virtual(raw: &str) -> bool {
    let t = raw.trim();
    if t == WINDOWS_DRIVES_VIRTUAL_PATH {
        return true;
    }
    let stripped = t
        .strip_prefix(r"\\?\")
        .or_else(|| t.strip_prefix("//?/"))
        .or_else(|| t.strip_prefix(r"\\.\"))
        .or_else(|| t.strip_prefix("//./"))
        .unwrap_or(t);
    let b = stripped.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return has_zero_normalized_depth(&stripped[2..]);
    }
    if stripped.starts_with(['/', '\\']) {
        return has_zero_normalized_depth(stripped);
    }
    false
}

fn is_under_virtual_drives(raw: &str) -> bool {
    let t = raw.trim();
    t == WINDOWS_DRIVES_VIRTUAL_PATH
        || t.starts_with("__drives__/")
        || t.starts_with("__drives__\\")
}

fn protected_drives_error_response(requested_path: &str, message: impl Into<String>) -> ControlMsg {
    let mut resp = if cfg!(target_os = "windows") {
        list_directory(WINDOWS_DRIVES_VIRTUAL_PATH)
    } else {
        let safe_path = if requested_path.trim() == WINDOWS_DRIVES_VIRTUAL_PATH
            || is_under_virtual_drives(requested_path)
        {
            String::new()
        } else {
            requested_path.to_string()
        };
        ControlMsg::FileListResponse {
            path: safe_path,
            parent: None,
            entries: Vec::new(),
            error: None,
        }
    };
    if let ControlMsg::FileListResponse { error, .. } = &mut resp {
        *error = Some(message.into());
    }
    resp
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
            download_pending_names: HashMap::new(),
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
                if path.trim().is_empty()
                    || is_windows_drive_root_or_virtual(&path)
                    || is_under_virtual_drives(&path)
                {
                    return (
                        vec![protected_drives_error_response(
                            &path,
                            "mkdir refused: cannot create directory at drive root or virtual path",
                        )],
                        Vec::new(),
                    );
                }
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
                if old_path.trim().is_empty()
                    || is_windows_drive_root_or_virtual(&old_path)
                    || is_under_virtual_drives(&old_path)
                {
                    return (
                        vec![protected_drives_error_response(
                            &old_path,
                            "rename refused: cannot rename drive root or virtual path",
                        )],
                        Vec::new(),
                    );
                }
                let src = PathBuf::from(&old_path);
                let dst = PathBuf::from(&new_path);
                let parent = src
                    .parent()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                if new_path.trim().is_empty()
                    || is_windows_drive_root_or_virtual(&new_path)
                    || is_under_virtual_drives(&new_path)
                {
                    let mut resp = list_directory(&parent);
                    if let ControlMsg::FileListResponse { error, .. } = &mut resp {
                        *error = Some(
                            "rename refused: destination cannot be a drive root or virtual path"
                                .into(),
                        );
                    }
                    return (vec![resp], Vec::new());
                }
                let res = fs::rename(&src, &dst);
                let mut resp = list_directory(&parent);
                if let Err(e) = res
                    && let ControlMsg::FileListResponse { error, .. } = &mut resp {
                        *error = Some(format!("rename failed: {e}"));
                    }
                (vec![resp], Vec::new())
            }
            ControlMsg::FileDeleteRequest { path } => {
                if path.trim().is_empty()
                    || is_windows_drive_root_or_virtual(&path)
                    || is_under_virtual_drives(&path)
                {
                    return (
                        vec![protected_drives_error_response(
                            &path,
                            "delete refused: cannot delete drive root or virtual path",
                        )],
                        Vec::new(),
                    );
                }
                let target = PathBuf::from(&path);
                let parent = target
                    .parent()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let res = remove_path_clearing_readonly(&target);
                let mut resp = list_directory(&parent);
                if let Err(e) = res
                    && let ControlMsg::FileListResponse { error, .. } = &mut resp {
                        *error = Some(format!("delete failed: {e}"));
                    }
                (vec![resp], Vec::new())
            }
            ControlMsg::FileDownloadRequest {
                remote_path,
                transfer_id,
            } => {
                if remote_path.trim().is_empty()
                    || is_windows_drive_root_or_virtual(&remote_path)
                    || is_under_virtual_drives(&remote_path)
                {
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
        let (target_dir, rel_path, display_name) = match purpose {
            FileTransferPurpose::ClipboardStage { batch_id, .. } => {
                let safe_name = sanitize_filename(&raw_name);
                (
                    clipboard_batch_dir(batch_id),
                    PathBuf::from(&safe_name),
                    safe_name,
                )
            }
            FileTransferPurpose::DirectSave => {
                let rel = sanitize_relative_path(&raw_name);
                let display = rel.to_string_lossy().replace('\\', "/");
                let base = if let Some(override_dir) = self.download_dest_overrides.remove(&id) {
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

        if let FileTransferPurpose::ClipboardStage { batch_id, .. } = purpose
            && self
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
                staged_paths: Vec::new(),
            });
        entry.received = entry.received.saturating_add(1);
        if entry.aborted {
            let _ = fs::remove_file(&path);
            if let Some(parent) = path.parent() {
                let _ = fs::remove_dir(parent);
            }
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
        let _ = fs::remove_dir(clipboard_batch_dir(batch_id));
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
            if let FileTransferPurpose::ClipboardStage { batch_id, .. } = inc.purpose {
                let _ = fs::remove_dir(clipboard_batch_dir(batch_id));
            }
        }
        for (batch_id, batch) in self.clipboard_batches.drain() {
            for staged in batch.staged_paths {
                let _ = fs::remove_file(&staged);
                if let Some(parent) = staged.parent() {
                    let _ = fs::remove_dir(parent);
                }
            }
            let _ = fs::remove_dir(clipboard_batch_dir(batch_id));
        }
    }
}

fn make_part_path(parent_dir: &Path, id: u64) -> PathBuf {
    let seq = PART_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    parent_dir.join(format!(".rd-{}-{id}-{seq}.part", std::process::id()))
}

fn is_directory_or_dir_link(path: &Path) -> bool {
    let Ok(sym) = fs::symlink_metadata(path) else {
        return false;
    };
    if sym.file_type().is_dir() {
        return true;
    }
    if sym.file_type().is_symlink() {
        return fs::metadata(path).is_ok_and(|m| m.is_dir());
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        if (sym.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            return true;
        }
    }
    false
}

fn commit_part_file(
    part_path: &Path,
    final_path: &Path,
    conflict: FileConflictPolicy,
) -> std::io::Result<PathBuf> {
    let dest = if conflict == FileConflictPolicy::Rename && final_path.exists() {
        let parent = final_path.parent().unwrap_or_else(|| Path::new("."));
        let leaf = final_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "file.bin".to_string());
        unique_dest_path(parent, &leaf)
    } else {
        final_path.to_path_buf()
    };

    if conflict == FileConflictPolicy::Overwrite && is_directory_or_dir_link(&dest) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::IsADirectory,
            format!("cannot overwrite directory {}", dest.display()),
        ));
    }

    match fs::rename(part_path, &dest) {
        Ok(()) => Ok(dest),
        Err(first_err) if conflict == FileConflictPolicy::Overwrite && dest.exists() => {
            if is_directory_or_dir_link(&dest) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::IsADirectory,
                    format!("cannot overwrite directory {}", dest.display()),
                ));
            }
            // Fallback for platforms/filesystems (notably Windows with read-only targets) where
            // direct rename over an existing file fails: park the original in a sibling backup,
            // rename `.part` into place, and restore the backup if commit still fails.
            let parent = dest.parent().unwrap_or_else(|| Path::new("."));
            let seq = PART_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let backup = parent.join(format!(".rd-{}-{seq}.bak", std::process::id()));
            if fs::rename(&dest, &backup).is_err() {
                clear_readonly_file(&dest);
                fs::rename(&dest, &backup).map_err(|_| first_err)?;
            }
            match fs::rename(part_path, &dest) {
                Ok(()) => {
                    if fs::remove_file(&backup).is_err() {
                        clear_readonly_file(&backup);
                        let _ = fs::remove_file(&backup);
                    }
                    Ok(dest)
                }
                Err(commit_err) => {
                    let _ = fs::rename(&backup, &dest);
                    Err(commit_err)
                }
            }
        }
        Err(e) => Err(e),
    }
}

/// Remove a file, symlink, or directory without ever following symlinks across trees,
/// clearing any read-only permissions (common on Windows) on retry.
fn remove_path_clearing_readonly(target: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(target)?;
    if meta.file_type().is_symlink() {
        return match fs::remove_file(target) {
            Ok(()) => Ok(()),
            Err(e) => fs::remove_dir(target).map_err(|_| e),
        };
    }
    if meta.is_dir() {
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
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return;
        }
        let mut perms = meta.permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = perms.mode();
            if (mode & 0o200) == 0 {
                perms.set_mode(mode | 0o200);
                let _ = fs::set_permissions(path, perms);
            }
        }
        #[cfg(not(unix))]
        {
            if perms.readonly() {
                perms.set_readonly(false);
                let _ = fs::set_permissions(path, perms);
            }
        }
    }
}

fn clear_readonly_recursive(dir: &Path) {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return;
    }
    clear_readonly_file(dir);
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let p = entry.path();
            if ft.is_dir() {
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
        let Ok(ft) = item.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        has_child = true;
        if ft.is_dir() {
            collect_dir_recursive(&path, &child_rel, files, empty_dirs);
        } else if ft.is_file() {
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

    #[test]
    fn rejects_windows_drive_roots_and_virtual_paths() {
        assert!(is_windows_drive_root_or_virtual("__drives__"));
        assert!(is_windows_drive_root_or_virtual("C:\\"));
        assert!(is_windows_drive_root_or_virtual("d:/"));
        assert!(is_windows_drive_root_or_virtual("E:"));
        assert!(!is_windows_drive_root_or_virtual(r"C:\Users\alice"));
        assert!(!is_windows_drive_root_or_virtual("/tmp"));

        let mut engine = FileTransferEngine::new();
        for bad in ["__drives__", "C:\\", "D:/", ""] {
            let (del_msgs, _) = engine.handle_message(ControlMsg::FileDeleteRequest {
                path: bad.into(),
            });
            assert!(
                matches!(del_msgs.first(), Some(ControlMsg::FileListResponse { error: Some(_), .. })),
                "delete must reject {bad:?}"
            );
            let (rn_msgs, _) = engine.handle_message(ControlMsg::FileRenameRequest {
                old_path: bad.into(),
                new_path: r"C:\renamed".into(),
            });
            assert!(
                matches!(rn_msgs.first(), Some(ControlMsg::FileListResponse { error: Some(_), .. })),
                "rename must reject {bad:?}"
            );
            let (dl_msgs, dl_evs) = engine.handle_message(ControlMsg::FileDownloadRequest {
                remote_path: bad.into(),
                transfer_id: 99,
            });
            assert!(matches!(
                dl_msgs.first(),
                Some(ControlMsg::FileTransferFinish { id: 99, ok: false, .. })
            ));
            assert!(matches!(dl_evs.first(), Some(TransferEvent::Failed { id: 99, .. })));
        }
        for bad_mk in ["__drives__", "__drives__/foo", r"__drives__\bar", "C:\\", ""] {
            let (mk_msgs, _) = engine.handle_message(ControlMsg::FileMkdirRequest {
                path: bad_mk.into(),
            });
            assert!(
                matches!(mk_msgs.first(), Some(ControlMsg::FileListResponse { error: Some(_), .. })),
                "mkdir must reject {bad_mk:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn delete_and_collect_never_follow_symlinks() {
        use std::os::unix::fs::symlink;

        let root =
            std::env::temp_dir().join(format!("relaydesk-ft-symlink-{}", uuid::Uuid::new_v4()));
        let ext_dir = root.join("external");
        let work_dir = root.join("work");
        fs::create_dir_all(&ext_dir).unwrap();
        fs::create_dir_all(&work_dir).unwrap();

        let ext_file = ext_dir.join("keep.txt");
        fs::write(&ext_file, b"secret").unwrap();
        let mut perms = fs::metadata(&ext_file).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&ext_file, perms).unwrap();

        // Symlink inside `work_dir` pointing to `ext_dir` + self-referencing symlink cycle.
        let link_to_ext = work_dir.join("ext_link");
        symlink(&ext_dir, &link_to_ext).unwrap();
        let cycle_link = work_dir.join("self_loop");
        symlink(&work_dir, &cycle_link).unwrap();

        // Recursive collect must skip symlinks instead of looping / exfiltrating external files.
        let mut files = Vec::new();
        let mut empty_dirs = Vec::new();
        collect_dir_recursive(&work_dir, "work", &mut files, &mut empty_dirs);
        assert!(files.is_empty(), "symlinks must not be collected: {files:?}");

        // Deleting `link_to_ext` removes only the symlink and preserves `ext_dir/keep.txt` + perms.
        remove_path_clearing_readonly(&link_to_ext).unwrap();
        assert!(!link_to_ext.exists());
        assert!(ext_file.exists());
        assert!(fs::metadata(&ext_file).unwrap().permissions().readonly());

        // Restore write permission so cleanup succeeds.
        let mut wperms = fs::metadata(&ext_file).unwrap().permissions();
        wperms.set_readonly(false);
        fs::set_permissions(&ext_file, wperms).unwrap();
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn overwrite_preserves_original_file_on_cancel_error_and_drop() {
        let root = std::env::temp_dir().join(format!("relaydesk-ft-ow-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let dest_file = root.join("important.bin");
        fs::write(&dest_file, b"ORIGINAL-DATA").unwrap();

        let dest_dir = root.to_string_lossy().to_string();

        // 1. Cancel mid-transfer preserves original file and deletes `.part`.
        let mut recv = FileTransferEngine::new();
        let _ = recv.handle_message(ControlMsg::FileTransferStart {
            id: 1,
            name: "important.bin".into(),
            total_bytes: 100,
            dest_dir: dest_dir.clone(),
            purpose: FileTransferPurpose::DirectSave,
            conflict: FileConflictPolicy::Overwrite,
        });
        let _ = recv.handle_message(ControlMsg::FileTransferChunk {
            id: 1,
            offset: 0,
            data: b"partial".to_vec(),
        });
        assert_eq!(fs::read(&dest_file).unwrap(), b"ORIGINAL-DATA");
        let _ = recv.cancel_and_pump(1);
        assert_eq!(fs::read(&dest_file).unwrap(), b"ORIGINAL-DATA");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

        // 2. Out-of-order chunk error preserves original file and deletes `.part`.
        let _ = recv.handle_message(ControlMsg::FileTransferStart {
            id: 2,
            name: "important.bin".into(),
            total_bytes: 100,
            dest_dir: dest_dir.clone(),
            purpose: FileTransferPurpose::DirectSave,
            conflict: FileConflictPolicy::Overwrite,
        });
        let (replies, _) = recv.handle_message(ControlMsg::FileTransferChunk {
            id: 2,
            offset: 10,
            data: b"bad".to_vec(),
        });
        assert!(matches!(
            replies.first(),
            Some(ControlMsg::FileTransferFinish { id: 2, ok: false, .. })
        ));
        assert_eq!(fs::read(&dest_file).unwrap(), b"ORIGINAL-DATA");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

        // 3. Drop (disconnect mid-transfer) preserves original file and deletes `.part`.
        let _ = recv.handle_message(ControlMsg::FileTransferStart {
            id: 3,
            name: "important.bin".into(),
            total_bytes: 100,
            dest_dir: dest_dir.clone(),
            purpose: FileTransferPurpose::DirectSave,
            conflict: FileConflictPolicy::Overwrite,
        });
        let _ = recv.handle_message(ControlMsg::FileTransferChunk {
            id: 3,
            offset: 0,
            data: b"halfway".to_vec(),
        });
        drop(recv);
        assert_eq!(fs::read(&dest_file).unwrap(), b"ORIGINAL-DATA");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

        // 4. Successful completion atomically replaces original file.
        let mut recv2 = FileTransferEngine::new();
        let _ = recv2.handle_message(ControlMsg::FileTransferStart {
            id: 4,
            name: "important.bin".into(),
            total_bytes: 8,
            dest_dir,
            purpose: FileTransferPurpose::DirectSave,
            conflict: FileConflictPolicy::Overwrite,
        });
        let (replies, _) = recv2.handle_message(ControlMsg::FileTransferChunk {
            id: 4,
            offset: 0,
            data: b"NEW-DATA".to_vec(),
        });
        assert!(matches!(
            replies.first(),
            Some(ControlMsg::FileTransferFinish { id: 4, ok: true, .. })
        ));
        assert_eq!(fs::read(&dest_file).unwrap(), b"NEW-DATA");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn outgoing_cancel_and_truncation_pump_pending_queue() {
        let root = std::env::temp_dir().join(format!("relaydesk-ft-pump-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let f1 = root.join("f1.bin");
        let f2 = root.join("f2.bin");
        let f3 = root.join("f3.bin");
        let big = vec![7u8; FILE_CHUNK_SIZE * 2];
        fs::write(&f1, &big).unwrap();
        fs::write(&f2, &big).unwrap();
        fs::write(&f3, b"third-file").unwrap();

        let mut sender = FileTransferEngine::new();
        let mut next_id = 1u64;
        let mut alloc = || {
            let id = next_id;
            next_id += 1;
            id
        };
        for p in [&f1, &f2, &f3] {
            let _ = sender.enqueue_outgoing_path(
                &mut alloc,
                p,
                root.to_string_lossy().to_string(),
                FileTransferPurpose::DirectSave,
                FileConflictPolicy::Rename,
                true,
            );
        }
        assert_eq!(sender.outgoing.len(), 2);
        assert_eq!(sender.pending_outgoing.len(), 1);

        // Canceling transfer 1 must emit Failed, send Cancel, and immediately pump queued transfer 3.
        let (msgs, evs) = sender.cancel_and_pump(1);
        assert!(msgs.iter().any(|m| matches!(m, ControlMsg::FileTransferCancel { id: 1 })));
        assert!(msgs.iter().any(|m| matches!(m, ControlMsg::FileTransferStart { id: 3, .. })));
        assert!(evs.iter().any(|e| matches!(
            e,
            TransferEvent::Failed {
                id: 1,
                is_upload: true,
                error,
                ..
            } if error == "canceled"
        )));
        assert!(sender.pending_outgoing.is_empty());

        // Canceling a queued transfer (before it starts) must also emit Failed.
        let f4 = root.join("f4.bin");
        fs::write(&f4, b"queued-file").unwrap();
        let _ = sender.enqueue_outgoing_path(
            &mut alloc,
            &f4,
            root.to_string_lossy().to_string(),
            FileTransferPurpose::DirectSave,
            FileConflictPolicy::Rename,
            true,
        );
        let (_, q_evs) = sender.cancel_and_pump(4);
        assert!(q_evs.iter().any(|e| matches!(
            e,
            TransferEvent::Failed {
                id: 4,
                name,
                is_upload: true,
                error,
            } if name == "f4.bin" && error == "canceled"
        )));

        // Truncating active transfer 2 mid-read must emit Finish(ok:false), remove it, and not hang.
        fs::write(&f2, b"tiny").unwrap();
        // Force EOF on the already-open handle's next chunk by shrinking file past current offset.
        let (ack_msgs, ack_evs) = sender.handle_message(ControlMsg::FileTransferAck {
            id: 2,
            next_offset: FILE_CHUNK_SIZE as u64,
        });
        assert!(ack_msgs.iter().any(|m| matches!(
            m,
            ControlMsg::FileTransferFinish { id: 2, ok: false, .. }
        )));
        assert!(ack_evs.iter().any(|e| matches!(e, TransferEvent::Failed { id: 2, .. })));
        assert!(!sender.outgoing.contains_key(&2));

        // Canceling an active incoming transfer and a pre-start download must both emit Failed.
        let mut recv = FileTransferEngine::new();
        let _ = recv.handle_message(ControlMsg::FileTransferStart {
            id: 50,
            name: "incoming.bin".into(),
            total_bytes: 100,
            dest_dir: root.to_string_lossy().to_string(),
            purpose: FileTransferPurpose::DirectSave,
            conflict: FileConflictPolicy::Rename,
        });
        let (_, inc_evs) = recv.cancel_and_pump(50);
        assert!(inc_evs.iter().any(|e| matches!(
            e,
            TransferEvent::Failed {
                id: 50,
                name,
                is_upload: false,
                error,
            } if name == "incoming.bin" && error == "canceled"
        )));

        recv.register_download_dest_with_name(51, root.clone(), "pending.bin".into());
        let (_, dl_evs) = recv.cancel_and_pump(51);
        assert!(dl_evs.iter().any(|e| matches!(
            e,
            TransferEvent::Failed {
                id: 51,
                name,
                is_upload: false,
                error,
            } if name == "pending.bin" && error == "canceled"
        )));
        assert!(recv.download_pending_names.is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn overwrite_refuses_directory_and_dir_symlink_without_bak_or_part() {
        let root = std::env::temp_dir().join(format!("relaydesk-ft-owdir-{}", uuid::Uuid::new_v4()));
        let target_dir = root.join("existing_dir");
        fs::create_dir_all(&target_dir).unwrap();
        let sentinel = target_dir.join("keep.txt");
        fs::write(&sentinel, b"KEEP-ME").unwrap();

        let dest_dir = root.to_string_lossy().to_string();
        let mut recv = FileTransferEngine::new();

        // 1. on_incoming_start rejects overwriting an existing directory before creating `.part`.
        let (msgs, evs) = recv.handle_message(ControlMsg::FileTransferStart {
            id: 1,
            name: "existing_dir".into(),
            total_bytes: 5,
            dest_dir: dest_dir.clone(),
            purpose: FileTransferPurpose::DirectSave,
            conflict: FileConflictPolicy::Overwrite,
        });
        assert!(matches!(
            msgs.first(),
            Some(ControlMsg::FileTransferFinish { id: 1, ok: false, error: Some(e) })
                if e.contains("directory")
        ));
        assert!(matches!(evs.first(), Some(TransferEvent::Failed { id: 1, .. })));
        assert_eq!(fs::read(&sentinel).unwrap(), b"KEEP-ME");
        let names: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["existing_dir"]);

        // 2. Direct commit_part_file also refuses overwriting an existing directory (TOCTOU guard).
        let part = make_part_path(&root, 2);
        fs::write(&part, b"payload").unwrap();
        assert!(commit_part_file(&part, &target_dir, FileConflictPolicy::Overwrite).is_err());
        let _ = fs::remove_file(&part);
        assert_eq!(fs::read(&sentinel).unwrap(), b"KEEP-ME");

        // 3. Symlink to a directory must also be rejected without hiding the link/target in `.bak`.
        #[cfg(unix)]
        {
            let link_path = root.join("dir_link");
            std::os::unix::fs::symlink(&target_dir, &link_path).unwrap();
            let (lmsgs, levs) = recv.handle_message(ControlMsg::FileTransferStart {
                id: 3,
                name: "dir_link".into(),
                total_bytes: 5,
                dest_dir,
                purpose: FileTransferPurpose::DirectSave,
                conflict: FileConflictPolicy::Overwrite,
            });
            assert!(matches!(
                lmsgs.first(),
                Some(ControlMsg::FileTransferFinish { id: 3, ok: false, error: Some(e) })
                    if e.contains("directory")
            ));
            assert!(matches!(levs.first(), Some(TransferEvent::Failed { id: 3, .. })));
            let part3 = make_part_path(&root, 4);
            fs::write(&part3, b"payload").unwrap();
            assert!(commit_part_file(&part3, &link_path, FileConflictPolicy::Overwrite).is_err());
            let _ = fs::remove_file(&part3);
            assert!(fs::symlink_metadata(&link_path).unwrap().file_type().is_symlink());
            assert_eq!(fs::read(&sentinel).unwrap(), b"KEEP-ME");
            let mut after: Vec<_> = fs::read_dir(&root)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                .collect();
            after.sort();
            assert_eq!(after, vec!["dir_link", "existing_dir"]);
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_clipboard_batch_cleans_up_staged_files_and_map() {
        let mut recv = FileTransferEngine::new();
        let batch_id = 77_8899u64;
        let purpose = FileTransferPurpose::ClipboardStage {
            batch_id,
            batch_total: 2,
        };
        let batch_dir = std::env::temp_dir()
            .join("relaydesk-clip")
            .join(format!("batch-{batch_id}"));
        let _ = fs::remove_dir_all(&batch_dir);

        // File 1 succeeds, file 2 cancels -> staged file 1 and batch entry must be cleaned up.
        let _ = recv.handle_message(ControlMsg::FileTransferStart {
            id: 10,
            name: "first.txt".into(),
            total_bytes: 5,
            dest_dir: String::new(),
            purpose,
            conflict: FileConflictPolicy::Rename,
        });
        let _ = recv.handle_message(ControlMsg::FileTransferChunk {
            id: 10,
            offset: 0,
            data: b"hello".to_vec(),
        });
        assert!(batch_dir.join("first.txt").exists());
        assert_eq!(recv.clipboard_batches.len(), 1);

        let _ = recv.handle_message(ControlMsg::FileTransferStart {
            id: 11,
            name: "second.txt".into(),
            total_bytes: 10,
            dest_dir: String::new(),
            purpose,
            conflict: FileConflictPolicy::Rename,
        });
        let _ = recv.handle_message(ControlMsg::FileTransferCancel { id: 11 });
        assert!(!batch_dir.join("first.txt").exists());
        assert!(recv.clipboard_batches.is_empty());

        // Reverse order: file 1 fails first, file 2 arrives later -> no leaked entry or file.
        let batch_id2 = 77_9900u64;
        let purpose2 = FileTransferPurpose::ClipboardStage {
            batch_id: batch_id2,
            batch_total: 2,
        };
        let _ = recv.handle_message(ControlMsg::FileTransferStart {
            id: 20,
            name: "a.txt".into(),
            total_bytes: 10,
            dest_dir: String::new(),
            purpose: purpose2,
            conflict: FileConflictPolicy::Rename,
        });
        let _ = recv.handle_message(ControlMsg::FileTransferFinish {
            id: 20,
            ok: false,
            error: Some("aborted".into()),
        });
        let (late_msgs, late_evs) = recv.handle_message(ControlMsg::FileTransferStart {
            id: 21,
            name: "b.txt".into(),
            total_bytes: 0,
            dest_dir: String::new(),
            purpose: purpose2,
            conflict: FileConflictPolicy::Rename,
        });
        assert!(matches!(
            late_msgs.first(),
            Some(ControlMsg::FileTransferFinish { id: 21, ok: false, .. })
        ));
        assert!(late_evs.iter().all(|e| !matches!(e, TransferEvent::ClipboardFilesReady(_))));
        assert!(recv.clipboard_batches.is_empty());
        let _ = fs::remove_dir_all(&batch_dir);
    }

    #[test]
    fn protected_paths_cover_roots_prefixes_and_unix_readonly_sets_owner_write_only() {
        for bad in [
            "__drives__",
            "C:",
            r"C:\",
            "d:/",
            r"C:\.",
            r"C:\foo\..",
            r"\\?\C:\",
            r"\\?\C:\foo\..",
            "/",
            r"\",
            "/.",
            "/tmp/..",
            "///",
        ] {
            assert!(
                is_windows_drive_root_or_virtual(bad),
                "expected protected root/virtual path for {bad:?}"
            );
        }
        for ok in [
            r"C:\Users\alice",
            r"C:\foo\..\bar",
            r"\\?\C:\Users",
            "/tmp",
            "/home/u/file.txt",
        ] {
            assert!(
                !is_windows_drive_root_or_virtual(ok),
                "unexpectedly rejected normal path {ok:?}"
            );
        }

        #[cfg(not(target_os = "windows"))]
        {
            let mut engine = FileTransferEngine::new();
            let (msgs, _) = engine.handle_message(ControlMsg::FileDeleteRequest {
                path: "/".into(),
            });
            assert!(matches!(
                msgs.first(),
                Some(ControlMsg::FileListResponse { path, error: Some(_), .. })
                    if path == "/" && path != WINDOWS_DRIVES_VIRTUAL_PATH
            ));
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let root = std::env::temp_dir()
                .join(format!("relaydesk-ft-perm-{}", uuid::Uuid::new_v4()));
            let d = root.join("ro_dir");
            let f = d.join("ro.txt");
            fs::create_dir_all(&d).unwrap();
            fs::write(&f, b"x").unwrap();
            fs::set_permissions(&f, fs::Permissions::from_mode(0o444)).unwrap();
            fs::set_permissions(&d, fs::Permissions::from_mode(0o555)).unwrap();
            clear_readonly_file(&f);
            clear_readonly_file(&d);
            assert_eq!(fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o644);
            assert_eq!(fs::metadata(&d).unwrap().permissions().mode() & 0o777, 0o755);
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn clipboard_batch_pre_start_failure_and_drop_clean_up_staged_files() {
        let mut sender = FileTransferEngine::new();
        let mut recv = FileTransferEngine::new();
        let batch_id = 88_1122u64;
        let purpose = FileTransferPurpose::ClipboardStage {
            batch_id,
            batch_total: 2,
        };
        let batch_dir = std::env::temp_dir()
            .join("relaydesk-clip")
            .join(format!("batch-{batch_id}"));
        let _ = fs::remove_dir_all(&batch_dir);

        // File 1 arrives and stages on receiver.
        let _ = recv.handle_message(ControlMsg::FileTransferStart {
            id: 1,
            name: "one.txt".into(),
            total_bytes: 3,
            dest_dir: String::new(),
            purpose,
            conflict: FileConflictPolicy::Rename,
        });
        let _ = recv.handle_message(ControlMsg::FileTransferChunk {
            id: 1,
            offset: 0,
            data: b"abc".to_vec(),
        });
        assert!(batch_dir.join("one.txt").exists());

        // File 2 does not exist on sender -> emits Start(1) + Finish(ok:false) so receiver aborts.
        let mut next_id = 2u64;
        let mut alloc = || {
            let id = next_id;
            next_id += 1;
            id
        };
        let (fail_msgs, _) = sender.enqueue_outgoing_path(
            &mut alloc,
            Path::new("/nonexistent/relaydesk_missing_clip.bin"),
            String::new(),
            purpose,
            FileConflictPolicy::Rename,
            true,
        );
        assert!(fail_msgs.iter().any(|m| matches!(m, ControlMsg::FileTransferStart { id: 2, .. })));
        assert!(fail_msgs.iter().any(|m| matches!(
            m,
            ControlMsg::FileTransferFinish { id: 2, ok: false, .. }
        )));
        for m in fail_msgs {
            let _ = recv.handle_message(m);
        }
        assert!(!batch_dir.join("one.txt").exists());
        assert!(recv.clipboard_batches.is_empty());

        // Incomplete batch left on receiver must also be removed on Drop.
        let batch_id2 = 88_3344u64;
        let purpose2 = FileTransferPurpose::ClipboardStage {
            batch_id: batch_id2,
            batch_total: 2,
        };
        let batch_dir2 = std::env::temp_dir()
            .join("relaydesk-clip")
            .join(format!("batch-{batch_id2}"));
        let _ = fs::remove_dir_all(&batch_dir2);
        let _ = recv.handle_message(ControlMsg::FileTransferStart {
            id: 10,
            name: "keep_temp.txt".into(),
            total_bytes: 2,
            dest_dir: String::new(),
            purpose: purpose2,
            conflict: FileConflictPolicy::Rename,
        });
        let _ = recv.handle_message(ControlMsg::FileTransferChunk {
            id: 10,
            offset: 0,
            data: b"hi".to_vec(),
        });
        assert!(batch_dir2.join("keep_temp.txt").exists());
        drop(recv);
        assert!(!batch_dir2.join("keep_temp.txt").exists());
        assert!(!batch_dir2.exists());
    }

    #[test]
    fn peer_cancel_clears_pending_outgoing_and_finish_emits_pending_download_events() {
        // 1. Peer canceling a queued outgoing transfer removes it and emits Failed.
        let mut host = FileTransferEngine::new();
        host.pending_outgoing.push_back(PendingOutgoing {
            id: 77,
            local_path: PathBuf::from("/nonexistent"),
            remote_name: "queued.bin".into(),
            dest_dir: String::new(),
            purpose: FileTransferPurpose::DirectSave,
            conflict: FileConflictPolicy::Rename,
            is_upload: false,
        });
        let (_, evs) = host.handle_message(ControlMsg::FileTransferCancel { id: 77 });
        assert!(host.pending_outgoing.is_empty());
        assert!(matches!(
            evs.as_slice(),
            [TransferEvent::Failed { id: 77, name, .. }] if name == "queued.bin"
        ));

        // 2. Viewer receiving pre-start Finish(ok=false) or Finish(ok=true) for an empty folder
        //    emits Failed / Completed from `download_pending_names`.
        let mut viewer = FileTransferEngine::new();
        viewer.download_pending_names.insert(88, "secret.txt".into());
        let (_, fail_evs) = viewer.handle_message(ControlMsg::FileTransferFinish {
            id: 88,
            ok: false,
            error: Some("access denied".into()),
        });
        assert!(matches!(
            fail_evs.as_slice(),
            [TransferEvent::Failed { id: 88, name, error, .. }]
                if name == "secret.txt" && error == "access denied"
        ));

        viewer.download_pending_names.insert(89, "empty_dir".into());
        let (_, ok_evs) = viewer.handle_message(ControlMsg::FileTransferFinish {
            id: 89,
            ok: true,
            error: None,
        });
        assert!(matches!(
            ok_evs.as_slice(),
            [TransferEvent::Completed { id: 89, name, .. }] if name == "empty_dir"
        ));
    }
}
