use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// Text clipboard synchronizer with loop prevention.
/// Initializes lazily and degrades gracefully on headless environments.
pub struct ClipboardSync {
    inner: Option<arboard::Clipboard>,
    last_hash: u64,
}

impl Default for ClipboardSync {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipboardSync {
    pub fn new() -> Self {
        let inner = arboard::Clipboard::new().ok();
        let last_hash = inner
            .as_ref()
            .and_then(|_| None)
            .unwrap_or(0);
        Self { inner, last_hash }
    }

    pub fn is_available(&self) -> bool {
        self.inner.is_some()
    }

    /// Apply text received from the remote peer, recording its hash so `poll_local_change`
    /// will not echo it back.
    pub fn set_from_remote(&mut self, text: &str) {
        let h = hash_str(text);
        if h == self.last_hash {
            return;
        }
        if let Some(cb) = self.inner.as_mut() {
            if cb.set_text(text.to_owned()).is_ok() {
                self.last_hash = h;
            }
        }
    }

    /// Returns `Some(text)` if the local system clipboard text changed since last check.
    pub fn poll_local_change(&mut self) -> Option<String> {
        let cb = self.inner.as_mut()?;
        let text = cb.get_text().ok()?;
        if text.is_empty() {
            return None;
        }
        let h = hash_str(&text);
        if h == self.last_hash {
            return None;
        }
        self.last_hash = h;
        Some(text)
    }
}

fn hash_str(s: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    s.hash(&mut hasher);
    hasher.finish()
}
