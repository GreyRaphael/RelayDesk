use anyhow::{Context, Result};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use image::{ImageEncoder, codecs::png::PngEncoder};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use std::borrow::Cow;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use std::collections::hash_map::DefaultHasher;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, Ordering},
};
use std::time::Duration;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use std::time::UNIX_EPOCH;
use tokio::sync::mpsc;

/// Maximum UTF-8 byte length of text synchronized over clipboard (8 MiB, safely under the 16 MiB frame limit).
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 8 * 1024 * 1024;
/// Maximum compressed PNG image size synchronized over clipboard (8 MiB).
pub const MAX_CLIPBOARD_IMAGE_PNG_BYTES: usize = 8 * 1024 * 1024;
/// Maximum total size of files auto-synchronized when copied via Ctrl+C / Ctrl+V (25 MiB).
pub const MAX_CLIPBOARD_FILES_TOTAL_BYTES: u64 = 25 * 1024 * 1024;
/// Maximum file count auto-synchronized via clipboard.
pub const MAX_CLIPBOARD_FILES_COUNT: usize = 20;

/// Returns `true` when `text` is non-empty and fits safely within the wire-frame limit.
pub fn is_clipboard_text_within_limit(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_CLIPBOARD_TEXT_BYTES
}

/// Filter to existing regular files and cap at [`MAX_CLIPBOARD_FILES_COUNT`],
/// returning `(kept_files, skipped_count)`.
pub fn take_clipboard_files(paths: Vec<PathBuf>) -> (Vec<PathBuf>, usize) {
    let mut kept = Vec::new();
    let mut skipped = 0usize;
    for p in paths {
        if !p.is_file() {
            continue;
        }
        if kept.len() < MAX_CLIPBOARD_FILES_COUNT {
            kept.push(p);
        } else {
            skipped = skipped.saturating_add(1);
        }
    }
    (kept, skipped)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardChange {
    Text(String),
    ImagePng(Vec<u8>),
    Files { paths: Vec<PathBuf>, truncated: usize },
}

/// Text, PNG image, and file-list clipboard synchronizer with loop prevention.
/// Degrades gracefully on headless or mobile environments where desktop `arboard` is absent.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub struct ClipboardSync {
    inner: Option<arboard::Clipboard>,
    last_hash: u64,
}

#[cfg(any(target_os = "android", target_os = "ios"))]
pub struct ClipboardSync;

impl Default for ClipboardSync {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(any(target_os = "android", target_os = "ios"))]
impl ClipboardSync {
    pub fn new() -> Self {
        Self
    }

    pub fn is_available(&self) -> bool {
        false
    }

    pub fn set_from_remote(&mut self, _text: &str) {}

    pub fn set_image_png_from_remote(&mut self, _png: &[u8]) -> bool {
        false
    }

    pub fn set_files_from_remote(&mut self, _paths: &[PathBuf]) -> bool {
        false
    }

    pub fn poll_local_change(&mut self) -> Option<ClipboardChange> {
        None
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl ClipboardSync {
    pub fn new() -> Self {
        let mut inner = arboard::Clipboard::new().ok();
        // Seed initial hash from current clipboard so newly opened sessions don't re-broadcast
        // stale clipboard contents until the user actually copies something new.
        let last_hash = inner
            .as_mut()
            .and_then(snapshot_current_hash)
            .unwrap_or(0);
        Self { inner, last_hash }
    }

    pub fn is_available(&self) -> bool {
        self.inner.is_some()
    }

    /// Apply text received from the remote peer, recording its hash to prevent echo loops.
    pub fn set_from_remote(&mut self, text: &str) {
        let h = hash_tagged(1, text.as_bytes());
        if h == self.last_hash {
            return;
        }
        if let Some(cb) = self.inner.as_mut() {
            if cb.set_text(text.to_owned()).is_ok() {
                self.last_hash = h;
            }
        }
    }

    /// Apply a PNG-encoded image received from the remote peer onto the local OS clipboard.
    pub fn set_image_png_from_remote(&mut self, png: &[u8]) -> bool {
        let Ok((w, h, rgba)) = decode_png_to_rgba(png) else {
            return false;
        };
        let hash = hash_image(w, h, &rgba);
        if hash == self.last_hash {
            return false;
        }
        if let Some(cb) = self.inner.as_mut() {
            let img = arboard::ImageData {
                width: w,
                height: h,
                bytes: Cow::Owned(rgba),
            };
            if cb.set_image(img).is_ok() {
                self.last_hash = hash;
                return true;
            }
        }
        false
    }

    /// Publish received staged files onto the local OS file clipboard so `Ctrl+V` pastes them.
    pub fn set_files_from_remote(&mut self, paths: &[PathBuf]) -> bool {
        if paths.is_empty() {
            return false;
        }
        let hash = hash_files(paths);
        if hash == self.last_hash {
            return false;
        }
        if let Some(cb) = self.inner.as_mut() {
            if cb.set().file_list(paths).is_ok() {
                self.last_hash = hash;
                return true;
            }
        }
        false
    }

    /// Poll for any local clipboard change (file list, text, or image).
    pub fn poll_local_change(&mut self) -> Option<ClipboardChange> {
        let cb = self.inner.as_mut()?;

        // 1. Check file list first (OS file copies often also place file paths as plain text).
        if let Ok(paths) = cb.get().file_list() {
            let (regular_files, truncated) = take_clipboard_files(paths);
            if !regular_files.is_empty() {
                if truncated > 0 {
                    tracing::warn!(
                        kept = regular_files.len(),
                        skipped = truncated,
                        max = MAX_CLIPBOARD_FILES_COUNT,
                        "clipboard file selection exceeded limit; truncating"
                    );
                }
                let total_bytes: u64 = regular_files
                    .iter()
                    .filter_map(|p| std::fs::metadata(p).ok().map(|m| m.len()))
                    .sum();
                let h = hash_files(&regular_files);
                if h != self.last_hash {
                    self.last_hash = h;
                    if total_bytes <= MAX_CLIPBOARD_FILES_TOTAL_BYTES {
                        return Some(ClipboardChange::Files {
                            paths: regular_files,
                            truncated,
                        });
                    }
                }
                return None;
            }
        }

        // 2. Check plain text.
        if let Ok(text) = cb.get_text() {
            if !text.is_empty() {
                let h = hash_tagged(1, text.as_bytes());
                if h != self.last_hash {
                    self.last_hash = h;
                    if is_clipboard_text_within_limit(&text) {
                        return Some(ClipboardChange::Text(text));
                    }
                    tracing::warn!(
                        bytes = text.len(),
                        max = MAX_CLIPBOARD_TEXT_BYTES,
                        "skipping clipboard text sync exceeding size limit"
                    );
                }
                return None;
            }
        }

        // 3. Check image data and compress to PNG.
        if let Ok(img) = cb.get_image() {
            if img.width > 0 && img.height > 0 && !img.bytes.is_empty() {
                let h = hash_image(img.width, img.height, img.bytes.as_ref());
                if h != self.last_hash {
                    self.last_hash = h;
                    if let Ok(png) = encode_rgba_to_png(img.width, img.height, img.bytes.as_ref()) {
                        if png.len() <= MAX_CLIPBOARD_IMAGE_PNG_BYTES {
                            return Some(ClipboardChange::ImagePng(png));
                        }
                    }
                }
            }
        }

        None
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn encode_rgba_to_png(width: usize, height: usize, rgba: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let encoder = PngEncoder::new(&mut out);
    encoder
        .write_image(rgba, width as u32, height as u32, image::ExtendedColorType::Rgba8)
        .context("failed to encode clipboard RGBA image to PNG")?;
    Ok(out)
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn decode_png_to_rgba(png: &[u8]) -> Result<(usize, usize, Vec<u8>)> {
    let img = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .context("failed to decode clipboard PNG image")?
        .to_rgba8();
    let (w, h) = img.dimensions();
    Ok((w as usize, h as usize, img.into_raw()))
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn snapshot_current_hash(cb: &mut arboard::Clipboard) -> Option<u64> {
    if let Ok(paths) = cb.get().file_list() {
        let (regular, _) = take_clipboard_files(paths);
        if !regular.is_empty() {
            return Some(hash_files(&regular));
        }
    }
    if let Ok(text) = cb.get_text() {
        if !text.is_empty() {
            return Some(hash_tagged(1, text.as_bytes()));
        }
    }
    if let Ok(img) = cb.get_image() {
        if img.width > 0 && img.height > 0 {
            return Some(hash_image(img.width, img.height, img.bytes.as_ref()));
        }
    }
    None
}

enum RemoteClipboardApply {
    Text(String),
    ImagePng(Vec<u8>),
    Files(Vec<PathBuf>),
}

const WORKER_INIT: u8 = 0;
const WORKER_AVAILABLE: u8 = 1;
const WORKER_UNAVAILABLE: u8 = 2;

/// Non-blocking clipboard worker running OS clipboard I/O and PNG image compression/decompression
/// on a dedicated background thread so the async control loop (mouse/keyboard/ping) never stalls.
pub struct ClipboardWorker {
    apply_tx: Option<std::sync::mpsc::SyncSender<RemoteClipboardApply>>,
    state: Arc<AtomicU8>,
    stop: Arc<AtomicBool>,
}

impl ClipboardWorker {
    pub fn spawn() -> (Self, mpsc::Receiver<ClipboardChange>) {
        let (local_tx, local_rx) = mpsc::channel::<ClipboardChange>(4);
        let stop = Arc::new(AtomicBool::new(false));

        #[cfg(any(target_os = "android", target_os = "ios"))]
        {
            let _ = local_tx;
            return (
                Self {
                    apply_tx: None,
                    state: Arc::new(AtomicU8::new(WORKER_UNAVAILABLE)),
                    stop,
                },
                local_rx,
            );
        }

        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            let (apply_tx, apply_rx) = std::sync::mpsc::sync_channel::<RemoteClipboardApply>(8);
            let state = Arc::new(AtomicU8::new(WORKER_INIT));
            let state_bg = Arc::clone(&state);
            let stop_bg = Arc::clone(&stop);

            let _ = std::thread::Builder::new()
                .name("relaydesk-clipboard".into())
                .spawn(move || {
                    if stop_bg.load(Ordering::Acquire) {
                        state_bg.store(WORKER_UNAVAILABLE, Ordering::Release);
                        return;
                    }
                    let mut sync = ClipboardSync::new();
                    if !sync.is_available() {
                        state_bg.store(WORKER_UNAVAILABLE, Ordering::Release);
                        return;
                    }
                    state_bg.store(WORKER_AVAILABLE, Ordering::Release);
                    while !stop_bg.load(Ordering::Acquire) {
                        match apply_rx.recv_timeout(Duration::from_millis(750)) {
                            Ok(RemoteClipboardApply::Text(t)) => sync.set_from_remote(&t),
                            Ok(RemoteClipboardApply::ImagePng(png)) => {
                                let _ = sync.set_image_png_from_remote(&png);
                            }
                            Ok(RemoteClipboardApply::Files(paths)) => {
                                let _ = sync.set_files_from_remote(&paths);
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                if stop_bg.load(Ordering::Acquire) {
                                    break;
                                }
                                if let Some(change) = sync.poll_local_change() {
                                    if stop_bg.load(Ordering::Acquire)
                                        || local_tx.blocking_send(change).is_err()
                                    {
                                        break;
                                    }
                                }
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                });

            (
                Self {
                    apply_tx: Some(apply_tx),
                    state,
                    stop,
                },
                local_rx,
            )
        }
    }

    pub fn is_available(&self) -> bool {
        self.state.load(Ordering::Acquire) == WORKER_AVAILABLE
    }

    /// Enqueue remote clipboard text onto the background `arboard` worker.
    /// Returns `true` when the desktop worker owns OS clipboard writes (including during
    /// startup initialization) so callers never double-write via NSH `set_clipboard_text`.
    pub fn apply_text(&self, text: String) -> bool {
        if self.state.load(Ordering::Acquire) == WORKER_UNAVAILABLE {
            return false;
        }
        if let Some(tx) = &self.apply_tx {
            let _ = tx.try_send(RemoteClipboardApply::Text(text));
            true
        } else {
            false
        }
    }

    /// Enqueue a remote PNG image onto the background `arboard` worker (buffering during
    /// desktop startup initialization instead of dropping early images).
    pub fn apply_image_png(&self, png: Vec<u8>) -> bool {
        if self.state.load(Ordering::Acquire) == WORKER_UNAVAILABLE {
            return false;
        }
        self.apply_tx
            .as_ref()
            .is_some_and(|tx| tx.try_send(RemoteClipboardApply::ImagePng(png)).is_ok())
    }

    pub fn apply_files(&self, paths: Vec<PathBuf>) {
        if self.state.load(Ordering::Acquire) == WORKER_UNAVAILABLE {
            return;
        }
        if let Some(tx) = &self.apply_tx {
            let _ = tx.try_send(RemoteClipboardApply::Files(paths));
        }
    }
}

impl Drop for ClipboardWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // Dropping the sender immediately wakes `apply_rx.recv_timeout`.
        // Never blockingly `join()` here: `Drop` runs inside Tokio async tasks, and Linux
        // X11/Wayland clipboard selection queries inside `arboard` can block for several seconds.
        self.apply_tx.take();
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn hash_tagged(tag: u8, bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    tag.hash(&mut hasher);
    bytes.hash(&mut hasher);
    hasher.finish()
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn hash_image(width: usize, height: usize, rgba: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    2u8.hash(&mut hasher);
    width.hash(&mut hasher);
    height.hash(&mut hasher);
    rgba.hash(&mut hasher);
    hasher.finish()
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn hash_files(paths: &[PathBuf]) -> u64 {
    let mut hasher = DefaultHasher::new();
    3u8.hash(&mut hasher);
    for p in paths {
        p.hash(&mut hasher);
        if let Ok(meta) = std::fs::metadata(p) {
            meta.len().hash(&mut hasher);
            if let Ok(mtime) = meta.modified() {
                if let Ok(dur) = mtime.duration_since(UNIX_EPOCH) {
                    dur.as_secs().hash(&mut hasher);
                }
            }
        }
    }
    hasher.finish()
}

#[cfg(all(test, not(any(target_os = "android", target_os = "ios"))))]
mod tests {
    use super::*;

    #[test]
    fn clipboard_png_roundtrip_preserves_rgba_pixels() {
        let rgba = vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 128,
        ];
        let png = encode_rgba_to_png(2, 2, &rgba).unwrap();
        assert!(png.starts_with(&[0x89, b'P', b'N', b'G']));
        let (w, h, decoded) = decode_png_to_rgba(&png).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(decoded, rgba);
    }

    #[test]
    fn clipboard_text_limit_rejects_empty_and_oversized_payloads() {
        assert!(!is_clipboard_text_within_limit(""));
        assert!(is_clipboard_text_within_limit("hello"));
        let at_limit = "a".repeat(MAX_CLIPBOARD_TEXT_BYTES);
        assert!(is_clipboard_text_within_limit(&at_limit));
        let over_limit = "a".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1);
        assert!(!is_clipboard_text_within_limit(&over_limit));
    }

    #[test]
    fn take_clipboard_files_caps_count_and_reports_truncated() {
        let dir = std::env::temp_dir().join(format!("relaydesk-cb-cap-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut inputs = Vec::new();
        for i in 0..(MAX_CLIPBOARD_FILES_COUNT + 3) {
            let p = dir.join(format!("f{i}.txt"));
            std::fs::write(&p, b"x").unwrap();
            inputs.push(p);
        }
        inputs.push(dir.join("missing.txt"));
        let (kept, skipped) = take_clipboard_files(inputs);
        assert_eq!(kept.len(), MAX_CLIPBOARD_FILES_COUNT);
        assert_eq!(skipped, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clipboard_worker_buffers_during_init_and_rejects_when_unavailable() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<RemoteClipboardApply>(4);
        let worker_init = ClipboardWorker {
            apply_tx: Some(tx),
            state: Arc::new(AtomicU8::new(WORKER_INIT)),
            stop: Arc::new(AtomicBool::new(false)),
        };
        assert!(worker_init.apply_text("hello".into()));
        assert!(worker_init.apply_image_png(vec![0x89, b'P', b'N', b'G']));
        assert!(matches!(rx.try_recv(), Ok(RemoteClipboardApply::Text(t)) if t == "hello"));
        assert!(matches!(rx.try_recv(), Ok(RemoteClipboardApply::ImagePng(_))));

        let worker_dead = ClipboardWorker {
            apply_tx: None,
            state: Arc::new(AtomicU8::new(WORKER_UNAVAILABLE)),
            stop: Arc::new(AtomicBool::new(true)),
        };
        assert!(!worker_dead.apply_text("hello".into()));
        assert!(!worker_dead.apply_image_png(vec![1, 2, 3]));
    }
}
