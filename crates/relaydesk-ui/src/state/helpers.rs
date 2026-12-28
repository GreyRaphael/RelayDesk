use super::session::TransferItem;
use crate::state::TerminalMode;
use nsh_core::prelude::*;
use relaydesk_core::{
    config::{AppConfig, SavedDeviceKind},
    transport::lan::DiscoveredLanPeer,
};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub fn picked_upload_base_dir() -> PathBuf {
    data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("relaydesk-upload")
}

/// Remove orphan temp staging entries inside `base_dir` older than `max_age`.
pub(crate) fn sweep_stale_upload_dirs(base_dir: &Path, max_age: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(base_dir) else {
        return 0;
    };
    let now = std::time::SystemTime::now();
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let is_stale = meta
            .modified()
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age >= max_age);
        if !is_stale {
            continue;
        }
        let ok = if meta.is_dir() {
            std::fs::remove_dir_all(&path).is_ok()
        } else {
            std::fs::remove_file(&path).is_ok()
        };
        if ok {
            removed += 1;
        }
    }
    removed
}

pub(super) fn sweep_stale_upload_dirs_async(base_dir: PathBuf, max_age: Duration) {
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        drop(rt.spawn_blocking(move || {
            let _ = sweep_stale_upload_dirs(&base_dir, max_age);
        }));
    } else {
        let _ = std::thread::spawn(move || {
            let _ = sweep_stale_upload_dirs(&base_dir, max_age);
        });
    }
}

/// Pure helper deciding whether host video streaming should be paused for a session tab.
pub(crate) fn should_pause_stream_for(
    active_tab_id: Option<u64>,
    tab_id: u64,
    terminal_mode: TerminalMode,
) -> bool {
    active_tab_id != Some(tab_id) || terminal_mode == TerminalMode::Full
}

/// Remove a staged mobile upload file and its unique parent directory inside `relaydesk-upload`.
pub fn remove_temp_upload(path: &Path) {
    let _ = std::fs::remove_file(path);
    if let Some(parent) = path.parent() {
        let inside_staging = parent
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|n| n == "relaydesk-upload");
        if inside_staging {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

pub fn remove_temp_upload_async(path: PathBuf) {
    remove_temp_uploads_async(vec![path]);
}

pub(super) fn remove_temp_uploads_async(paths: Vec<PathBuf>) {
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        drop(rt.spawn_blocking(move || {
            for p in paths {
                remove_temp_upload(&p);
            }
        }));
    } else {
        let _ = std::thread::spawn(move || {
            for p in paths {
                remove_temp_upload(&p);
            }
        });
    }
}

/// Generate a uniform 6-digit PIN (`100000..=999999`) from OS CSPRNG (`Uuid::new_v4`)
/// using rejection sampling to avoid modulo bias.
pub(crate) fn random_6_digit_pin() -> String {
    const RANGE: u32 = 900_000;
    const LIMIT: u32 = (u32::MAX / RANGE) * RANGE;
    loop {
        let bytes = *uuid::Uuid::new_v4().as_bytes();
        let n = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if n < LIMIT {
            return format!("{:06}", 100_000 + (n % RANGE));
        }
    }
}

/// Merge the latest persisted Wayland Portal `restore_token` from the host backend into `cfg`
/// so GUI saves never clobber a freshly obtained token on disk.
pub(crate) fn merge_wayland_restore_token(cfg: &mut AppConfig, latest: Option<String>) {
    if let Some(tok) = latest.filter(|t| !t.is_empty()) {
        cfg.wayland_restore_token = Some(tok);
    }
}

/// Returns `true` when an API error chain indicates HTTP 401 Unauthorized (expired/revoked JWT).
pub(crate) fn is_http_unauthorized_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        let s = cause.to_string();
        s == "HTTP 401" || s.starts_with("HTTP 401:")
    })
}

/// Backfill missing `os` and placeholder `ip:port` name on saved records from `ViewerEvent::Connected`.
pub(crate) fn backfill_saved_device_meta(
    saved: &mut [relaydesk_core::config::SavedDevice],
    target_key: &str,
    os: &str,
    hostname: &str,
) -> bool {
    let mut changed = false;
    for dev in saved {
        if dev.key != target_key {
            continue;
        }
        if dev.os.trim().is_empty() && !os.trim().is_empty() {
            dev.os = os.trim().to_string();
            changed = true;
        }
        if !hostname.trim().is_empty()
            && let SavedDeviceKind::DirectLan { ip, port, .. } = &dev.kind
            && (dev.name.trim().is_empty() || dev.name == format!("{ip}:{port}"))
        {
            dev.name = hostname.trim().to_string();
            changed = true;
        }
    }
    changed
}

/// Backfill missing `os` on saved LAN direct records from newly discovered LAN peers.
pub(crate) fn backfill_saved_device_os(cfg: &mut AppConfig, peers: &[DiscoveredLanPeer]) -> bool {
    let mut changed = false;
    for dev in &mut cfg.saved_devices {
        if !dev.os.trim().is_empty() {
            continue;
        }
        if let SavedDeviceKind::DirectLan { ip, port, .. } = &dev.kind
            && let Some(peer) = peers
                .iter()
                .find(|p| p.ip == *ip && p.direct_port == *port && !p.os.trim().is_empty())
        {
            dev.os = peer.os.clone();
            changed = true;
        }
    }
    changed
}

/// Clear the stored plaintext LAN PIN for `key` in `saved_devices` after host PIN rejection.
pub(crate) fn clear_saved_lan_pin(cfg: &mut AppConfig, key: &str) -> bool {
    let mut changed = false;
    for dev in &mut cfg.saved_devices {
        if dev.key == key
            && let SavedDeviceKind::DirectLan { pin, .. } = &mut dev.kind
                && !pin.is_empty() {
                    pin.clear();
                    changed = true;
                }
    }
    changed
}

/// Record a staged upload path only when `enqueued && !closing`; otherwise remove only `path`.
pub(crate) fn apply_temp_upload_enqueue(
    map: &mut HashMap<String, VecDeque<PathBuf>>,
    closing: bool,
    enqueued: bool,
    remote_name: String,
    path: PathBuf,
    on_remove: impl FnOnce(PathBuf),
) {
    if closing || !enqueued {
        on_remove(path);
        return;
    }
    map.entry(remote_name).or_default().push_back(path);
}

/// Mark every in-flight transfer (`finished.is_none()`) as failed with `reason`.
pub(crate) fn fail_in_flight_transfers_list(list: &mut [TransferItem], reason: &str) -> usize {
    let mut updated = 0usize;
    for item in list.iter_mut() {
        if item.finished.is_none() {
            item.finished = Some((false, reason.to_string()));
            updated += 1;
        }
    }
    updated
}

/// Drain all staged upload paths and mark in-flight transfers failed on reconnect/disconnect.
#[cfg(test)]
pub(crate) fn reset_transfers_for_disconnect(
    staged: &mut HashMap<String, VecDeque<PathBuf>>,
    transfers: &mut [TransferItem],
    reason: &str,
) -> Vec<PathBuf> {
    let paths = staged.drain().flat_map(|(_, q)| q).collect();
    let detail = if reason.trim().is_empty() {
        "连接已中断".to_string()
    } else {
        format!("连接已中断 ({reason})")
    };
    fail_in_flight_transfers_list(transfers, &detail);
    paths
}

/// Cap transfer history to `max_len` by dropping the oldest finished items first, never evicting
/// active (`finished.is_none()`) transfers.
pub(crate) fn prune_transfers(list: &mut Vec<TransferItem>, max_len: usize) {
    while list.len() > max_len {
        if let Some(pos) = list.iter().rposition(|t| t.finished.is_some()) {
            list.remove(pos);
        } else {
            break;
        }
    }
}

/// Truncate buffered terminal output to at most `max_bytes` without slicing mid-UTF-8 character
/// or leaving an incomplete CSI (`ESC [`) / OSC (`ESC ]`) escape sequence at the front boundary.
pub(crate) fn truncate_terminal_history(hist: &mut Vec<u8>, max_bytes: usize) {
    if hist.len() <= max_bytes {
        return;
    }
    let mut drop_n = hist.len() - max_bytes;
    if let Some(rel_nl) = hist[drop_n..].iter().take(512).position(|&b| b == b'\n') {
        drop_n += rel_nl + 1;
    } else {
        while drop_n < hist.len() && (hist[drop_n] & 0xC0) == 0x80 {
            drop_n += 1;
        }
    }

    // If `drop_n` landed inside an ANSI CSI/OSC escape sequence started shortly before it,
    // advance past that sequence's terminator so replay never injects half an escape code.
    let lookback_start = drop_n.saturating_sub(64);
    if let Some(rel_esc) = hist[lookback_start..drop_n].iter().rposition(|&b| b == 0x1B) {
        let esc_idx = lookback_start + rel_esc;
        let body_start = esc_idx + 2;
        let scan_start = drop_n.max(body_start);
        if let Some(&intro) = hist.get(esc_idx + 1) {
            if intro == b'[' {
                // CSI ends on first final byte 0x40..=0x7E.
                let already_closed = body_start <= drop_n
                    && hist[body_start..drop_n]
                        .iter()
                        .any(|&b| (0x40..=0x7E).contains(&b));
                if !already_closed {
                    if scan_start >= hist.len() {
                        drop_n = hist.len();
                    } else if let Some(rel_end) = hist[scan_start..]
                        .iter()
                        .position(|&b| (0x40..=0x7E).contains(&b))
                    {
                        drop_n = scan_start + rel_end + 1;
                    } else {
                        drop_n = hist.len();
                    }
                }
            } else if intro == b']' {
                // OSC ends on BEL (0x07) or ST (`ESC \`).
                let mut closed = false;
                let mut i = body_start;
                while i < drop_n {
                    if hist[i] == 0x07
                        || (hist[i] == 0x1B && hist.get(i + 1) == Some(&b'\\'))
                    {
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    let mut j = scan_start;
                    let mut found_end = None;
                    while j < hist.len() {
                        if hist[j] == 0x07 {
                            found_end = Some(j + 1);
                            break;
                        }
                        if hist[j] == 0x1B && hist.get(j + 1) == Some(&b'\\') {
                            found_end = Some(j + 2);
                            break;
                        }
                        j += 1;
                    }
                    drop_n = found_end.unwrap_or(hist.len());
                }
            }
        }
    }

    hist.drain(..drop_n.min(hist.len()));
}

