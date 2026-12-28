//! Pure Rust 3-line sentinel-grid live Android IME state machine.

use nsh_core::element::Selection;
use relaydesk_proto::UnifiedKeyCode;

// ---------------------------------------------------------------------------
// 2. Pure Rust 3-Line Sentinel Grid Live Android IME Engine (Active Input State)
// ---------------------------------------------------------------------------

/// 3-line sentinel grid (`"  \n  \n  "`) with the caret centered at UTF-16 index 4:
/// - 1 space before the caret so Backspace always edits text and never stalls on an empty field.
/// - 1 space after the caret + 1 line above + 1 line below so Android soft keyboard built-in
///   Left / Right / Up / Down arrow keys (and Gboard spacebar cursor drag) always produce
///   detectable caret movements via `on_selection_change`.
pub const IME_GRID: &str = "  \n  \n  ";
/// Alternating reset sentinel (one extra trailing space on line 3) so a native reset echo
/// always differs from the resting grid and from a user Space typed after Backspace ate the
/// leading sentinel space (`"  \n \n  "` + `' '` == `IME_GRID`).
const IME_GRID_ALT: &str = "  \n  \n   ";
const IME_PREFIX: &str = "  \n ";
const IME_SUFFIX: &str = " \n  ";
const IME_SUFFIX_ALT: &str = " \n   ";
pub const IME_CENTER: u32 = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveImeAction {
    Text(String),
    KeyCombo(Vec<UnifiedKeyCode>),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveImeResult {
    pub actions: Vec<LiveImeAction>,
    /// When `Some(reset_text)`, caller should immediately replace the full native `EditText`
    /// range (`0..i32::MAX`, clamped to `edit.length()` on Android) with `reset_text`
    /// (alternating between `IME_GRID` and `IME_GRID_ALT` so user Space edits and reset echoes
    /// are never confused) and place caret at `IME_CENTER`.
    pub reset_text: Option<&'static str>,
}

/// 3-line sentinel-grid live IME engine for Android soft keyboards:
/// - Buffers Pinyin/CJK pre-edit while `composing == true` and flushes committed text
///   the moment composition finishes (`on_composition_change(composing = false)`).
/// - Sends Backspace reliably on every Android IME without ever re-sending/pasting old buffer text.
/// - Detects Left / Right / Up / Down arrow keys from Android soft keyboards via deferred
///   `on_selection_change` (ignoring selection shifts caused by text edits or composition).
/// - Combines single ASCII keystrokes and arrows with any latched virtual modifiers (`Ctrl`/`Alt`/`Shift`/`Win`).
pub struct MobileLiveImeState {
    composing: bool,
    active_grid: &'static str,
    last_middle: String,
    latest_text: String,
    pending_reset: bool,
    reset_target: &'static str,
    reset_baseline_text: Option<String>,
    reset_gen: u64,
    pending_reset_expired_during_compose: bool,
    last_expired_reset_target: Option<&'static str>,
    edit_gen: u64,
}

impl Default for MobileLiveImeState {
    fn default() -> Self {
        Self {
            composing: false,
            active_grid: IME_GRID,
            last_middle: String::new(),
            latest_text: IME_GRID.to_string(),
            pending_reset: false,
            reset_target: IME_GRID,
            reset_baseline_text: None,
            reset_gen: 0,
            pending_reset_expired_during_compose: false,
            last_expired_reset_target: None,
            edit_gen: 0,
        }
    }
}

impl MobileLiveImeState {
    pub fn reset(&mut self) {
        self.composing = false;
        self.active_grid = IME_GRID;
        self.last_middle.clear();
        self.latest_text = IME_GRID.to_string();
        self.pending_reset = false;
        self.reset_target = IME_GRID;
        self.reset_baseline_text = None;
        self.reset_gen = self.reset_gen.wrapping_add(1);
        self.pending_reset_expired_during_compose = false;
        self.last_expired_reset_target = None;
        self.edit_gen = self.edit_gen.wrapping_add(1);
    }

    pub fn on_submit(&mut self) {
        self.edit_gen = self.edit_gen.wrapping_add(1);
    }

    pub fn edit_gen(&self) -> u64 {
        self.edit_gen
    }

    pub fn reset_gen(&self) -> u64 {
        self.reset_gen
    }

    fn active_suffix(&self) -> &'static str {
        if self.active_grid == IME_GRID_ALT {
            IME_SUFFIX_ALT
        } else {
            IME_SUFFIX
        }
    }

    fn pick_reset_grid(&self, current_text: &str) -> &'static str {
        let candidate = if self.active_grid == IME_GRID {
            IME_GRID_ALT
        } else {
            IME_GRID
        };
        if candidate == current_text {
            self.active_grid
        } else {
            candidate
        }
    }

    fn begin_reset(&mut self, current_text: &str) -> &'static str {
        let target = self.pick_reset_grid(current_text);
        self.pending_reset = true;
        self.reset_target = target;
        self.reset_baseline_text = Some(current_text.to_string());
        self.last_expired_reset_target = None;
        self.reset_gen = self.reset_gen.wrapping_add(1);
        self.last_middle.clear();
        target
    }

    fn finish_reset(&mut self, grid: &'static str) {
        self.active_grid = grid;
        self.pending_reset = false;
        self.pending_reset_expired_during_compose = false;
        self.reset_target = grid;
        self.reset_baseline_text = None;
        self.last_expired_reset_target = None;
        self.reset_gen = self.reset_gen.wrapping_add(1);
        self.last_middle.clear();
        self.latest_text = grid.to_string();
    }

    /// Safety fallback when an expected native reset echo never arrived (e.g. dropped command):
    /// clears `pending_reset` so selection arrows and future resets never remain stuck forever,
    /// while remembering the expired target so a very late echo is swallowed without emitting
    /// spurious Backspaces. If the timeout fires while CJK composition is active, defer expiration
    /// until `on_composition_change(false)` so the reset does not get stuck permanently.
    pub fn expire_pending_reset(&mut self, captured_gen: u64) -> bool {
        if !self.pending_reset || self.reset_gen != captured_gen {
            return false;
        }
        if self.composing {
            self.pending_reset_expired_during_compose = true;
            return false;
        }
        self.pending_reset_expired_during_compose = false;
        let expired_target = self.reset_target;
        self.pending_reset = false;
        self.reset_baseline_text = None;
        self.last_expired_reset_target = Some(expired_target);
        let suffix = self.active_suffix();
        if self.latest_text.len() >= IME_PREFIX.len() + suffix.len()
            && self.latest_text.starts_with(IME_PREFIX)
            && self.latest_text.ends_with(suffix)
        {
            let mid = &self.latest_text[IME_PREFIX.len()..self.latest_text.len() - suffix.len()];
            self.last_middle = mid.to_string();
        } else {
            self.last_middle.clear();
        }
        true
    }

    pub fn expected_caret(&self) -> u32 {
        (IME_PREFIX.encode_utf16().count() + self.last_middle.encode_utf16().count()) as u32
    }

    pub fn on_change(
        &mut self,
        new_text: &str,
        active_mods: &[UnifiedKeyCode],
    ) -> LiveImeResult {
        self.edit_gen = self.edit_gen.wrapping_add(1);
        // Process an in-flight reset echo BEFORE checking `self.composing` so a reset landing
        // after the next Pinyin composition starts clears `pending_reset` instead of causing
        // 4 spurious Backspaces on commit and locking `resolve_selection_arrow()`.
        if self.pending_reset && new_text == self.reset_target {
            self.finish_reset(self.reset_target);
            return LiveImeResult::default();
        }
        if !self.pending_reset
            && let Some(expired_target) = self.last_expired_reset_target
            && new_text == expired_target
        {
            self.finish_reset(expired_target);
            return LiveImeResult::default();
        }
        self.latest_text = new_text.to_string();
        if self.composing {
            return LiveImeResult::default();
        }
        self.flush_diff(new_text, active_mods)
    }

    /// Invoked on `on_composition_change`. Note that NSH's Android `InputBox` reports
    /// `on_change` with the committed string BEFORE `on_composition_change(composing = false)`,
    /// so flushing here commits the finalized CJK text cleanly.
    pub fn on_composition_change(
        &mut self,
        composing: bool,
        active_mods: &[UnifiedKeyCode],
    ) -> LiveImeResult {
        self.edit_gen = self.edit_gen.wrapping_add(1);
        self.composing = composing;
        if !composing {
            if self.pending_reset_expired_during_compose {
                let reset_gen = self.reset_gen;
                self.expire_pending_reset(reset_gen);
            }
            let latest = self.latest_text.clone();
            return self.flush_diff(&latest, active_mods);
        }
        LiveImeResult::default()
    }

    /// Invoked on hardware/soft `on_key_press`.
    /// Note: `"Enter"` is intentionally omitted here because Android `InputBox.java`
    /// fires both `key("Enter")` (`on_key_press`) and `submit()` (`on_submit`) for soft
    /// keyboard action keys, committed `"\n"`, and hardware Enter; `on_submit` is the
    /// single source of truth for `Enter` (while hardware Shift/Alt+Enter inserts `"\n"`
    /// handled by `diff_segment`).
    pub fn on_key_press(
        &mut self,
        key: &str,
        active_mods: &[UnifiedKeyCode],
    ) -> Vec<LiveImeAction> {
        if self.composing {
            return Vec::new();
        }
        let code = match key {
            "Backspace" if self.latest_text.is_empty() => Some(UnifiedKeyCode::Backspace),
            "Delete" if self.latest_text.is_empty() => Some(UnifiedKeyCode::Delete),
            "ArrowLeft" => Some(UnifiedKeyCode::ArrowLeft),
            "ArrowRight" => Some(UnifiedKeyCode::ArrowRight),
            "ArrowUp" => Some(UnifiedKeyCode::ArrowUp),
            "ArrowDown" => Some(UnifiedKeyCode::ArrowDown),
            _ => None,
        };
        if let Some(c) = code {
            self.edit_gen = self.edit_gen.wrapping_add(1);
            let mut chord = active_mods.to_vec();
            chord.push(c);
            vec![LiveImeAction::KeyCombo(chord)]
        } else {
            Vec::new()
        }
    }

    /// Resolve a deferred `on_selection_change` (fired only when `edit_gen` did not advance,
    /// proving the caret moved without any text edit or IME composition).
    /// Returns `Some((action, recenter_caret_utf16))` if an arrow key was detected.
    pub fn resolve_selection_arrow(
        &mut self,
        captured_gen: u64,
        sel: Selection,
        active_mods: &[UnifiedKeyCode],
    ) -> Option<(LiveImeAction, u32)> {
        if captured_gen != self.edit_gen || self.composing || self.pending_reset {
            return None;
        }
        let expected = self.expected_caret();
        if sel.start == expected && sel.end == expected {
            return None;
        }
        let pos = if sel.end != expected { sel.end } else { sel.start };
        let expected_line = utf16_line_index(&self.latest_text, expected);
        let actual_line = utf16_line_index(&self.latest_text, pos);
        let arrow = if actual_line < expected_line {
            UnifiedKeyCode::ArrowUp
        } else if actual_line > expected_line {
            UnifiedKeyCode::ArrowDown
        } else if pos < expected {
            UnifiedKeyCode::ArrowLeft
        } else if pos > expected {
            UnifiedKeyCode::ArrowRight
        } else {
            return None;
        };
        let mut chord = active_mods.to_vec();
        chord.push(arrow);
        Some((LiveImeAction::KeyCombo(chord), expected))
    }

    fn flush_diff(
        &mut self,
        new_text: &str,
        active_mods: &[UnifiedKeyCode],
    ) -> LiveImeResult {
        let suffix = self.active_suffix();
        let active_grid = self.active_grid;
        if self.pending_reset {
            if new_text == self.reset_target {
                self.finish_reset(self.reset_target);
                return LiveImeResult::default();
            }
            if new_text.is_empty() && self.reset_baseline_text.as_deref() == Some("") {
                return LiveImeResult::default();
            }
            // User typed or backspaced again before the in-flight native full-range reset
            // landed: diff strictly against `reset_baseline_text` and do NOT queue a second
            // overlapping reset batch.
            let baseline = self
                .reset_baseline_text
                .clone()
                .unwrap_or_else(|| active_grid.to_string());
            let actions = diff_middle(&baseline, new_text, suffix, active_mods);
            self.reset_baseline_text = Some(new_text.to_string());
            return LiveImeResult {
                actions,
                reset_text: None,
            };
        }

        let expected_full = format!("{IME_PREFIX}{}{suffix}", self.last_middle);
        if new_text == expected_full {
            return LiveImeResult::default();
        }

        // Case A: 3-line sentinel prefix & suffix are intact (standard typing & in-word Backspace).
        if new_text.len() >= IME_PREFIX.len() + suffix.len()
            && new_text.starts_with(IME_PREFIX)
            && new_text.ends_with(suffix)
        {
            let new_middle = &new_text[IME_PREFIX.len()..new_text.len() - suffix.len()];
            let actions = diff_segment(&self.last_middle, new_middle, active_mods);
            if new_middle.chars().count() > 16 {
                let reset_text = self.begin_reset(new_text);
                return LiveImeResult {
                    actions,
                    reset_text: Some(reset_text),
                };
            }
            self.last_middle = new_middle.to_string();
            return LiveImeResult {
                actions,
                reset_text: None,
            };
        }

        // Case B: Edit crossed a grid boundary (Backspace ate leading sentinel space, Delete ate
        // trailing sentinel space, or a keyboard replaced the field). Never re-emit old text!
        let mut actions = Vec::new();
        if let Some(rest) = new_text.strip_prefix(active_grid) {
            // Guard against any stale character left appended after the sentinel grid.
            if !rest.is_empty() && !rest.trim_matches([' ', '\n']).is_empty() {
                actions = diff_segment("", rest, active_mods);
            }
        } else if let Some(rest) = new_text.strip_suffix(active_grid) {
            if !rest.is_empty() && !rest.trim_matches([' ', '\n']).is_empty() {
                actions = diff_segment("", rest, active_mods);
            }
        } else if let Some(before_suffix) = new_text.strip_suffix(suffix) {
            let old_before_suffix = format!("{IME_PREFIX}{}", self.last_middle);
            actions = diff_segment(&old_before_suffix, before_suffix, active_mods);
        } else if let Some(after_prefix) = new_text.strip_prefix(IME_PREFIX) {
            let old_after_prefix = format!("{}{suffix}", self.last_middle);
            if let Some(tail) = after_prefix.strip_prefix(&self.last_middle)
                && let Some(del) = sentinel_tail_deletes(suffix, tail)
            {
                for _ in 0..del {
                    let mut chord = active_mods.to_vec();
                    chord.push(UnifiedKeyCode::Delete);
                    actions.push(LiveImeAction::KeyCombo(chord));
                }
            } else if after_prefix.chars().count() < old_after_prefix.chars().count()
                && old_after_prefix.starts_with(after_prefix)
            {
                let mut chord = active_mods.to_vec();
                chord.push(UnifiedKeyCode::Delete);
                actions.push(LiveImeAction::KeyCombo(chord));
            } else {
                let cleaned = after_prefix.trim_end_matches([' ', '\n']);
                actions = diff_segment(&self.last_middle, cleaned, active_mods);
            }
        } else if new_text.is_empty() {
            let mut chord = active_mods.to_vec();
            chord.push(UnifiedKeyCode::Backspace);
            actions.push(LiveImeAction::KeyCombo(chord));
        } else if new_text.chars().count() < expected_full.chars().count() {
            // Shortened outside prefix/suffix (e.g. rapid multi-backspace across newline).
            let del = expected_full
                .chars()
                .count()
                .saturating_sub(new_text.chars().count())
                .min(4);
            for _ in 0..del {
                let mut chord = active_mods.to_vec();
                chord.push(UnifiedKeyCode::Backspace);
                actions.push(LiveImeAction::KeyCombo(chord));
            }
        } else {
            // Whole-field replacement (e.g. direct IME paste).
            let trimmed = new_text.trim_matches('\n');
            if !trimmed.is_empty() && trimmed != active_grid.trim_matches('\n') {
                actions.push(LiveImeAction::Text(trimmed.to_string()));
            }
        }

        let reset_text = self.begin_reset(new_text);
        LiveImeResult {
            actions,
            reset_text: Some(reset_text),
        }
    }
}

/// Returns the number of deleted characters (`1..=4`) when `new_tail` is formed by deleting
/// characters from anywhere inside `old_tail` (e.g. deleting the space right before `\n`
/// when pressing forward `Delete` at the end of the middle segment).
fn sentinel_tail_deletes(old_tail: &str, new_tail: &str) -> Option<usize> {
    let old_c: Vec<char> = old_tail.chars().collect();
    let new_c: Vec<char> = new_tail.chars().collect();
    if new_c.len() >= old_c.len() {
        return None;
    }
    let deleted = old_c.len() - new_c.len();
    if deleted > 4 {
        return None;
    }
    let mut oi = 0;
    let mut ni = 0;
    while oi < old_c.len() && ni < new_c.len() {
        if old_c[oi] == new_c[ni] {
            ni += 1;
        }
        oi += 1;
    }
    (ni == new_c.len()).then_some(deleted)
}

/// Diff two full strings by trimming their longest shared prefix and suffix (in chars) so
/// edits arriving while an `IME_GRID` reset is in flight emit only the incremental delta.
fn diff_middle(
    old_full: &str,
    new_full: &str,
    active_suffix: &str,
    active_mods: &[UnifiedKeyCode],
) -> Vec<LiveImeAction> {
    let old_chars: Vec<char> = old_full.chars().collect();
    let new_chars: Vec<char> = new_full.chars().collect();
    let prefix = old_chars
        .iter()
        .zip(new_chars.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let max_suffix = old_chars.len().min(new_chars.len()).saturating_sub(prefix);
    let suffix = old_chars[prefix..]
        .iter()
        .rev()
        .zip(new_chars[prefix..].iter().rev())
        .take(max_suffix)
        .take_while(|(a, b)| a == b)
        .count();
    let old_mid = &old_chars[prefix..old_chars.len() - suffix];
    let new_mid: String = new_chars[prefix..new_chars.len() - suffix].iter().collect();
    let prefix_bytes: usize = old_chars[..prefix].iter().map(|c| c.len_utf8()).sum();

    let mut actions = Vec::new();
    let del_count = old_mid.len().min(4);
    if del_count > 0
        && new_mid.is_empty()
        && new_full.starts_with(IME_PREFIX)
        && (old_full.starts_with(new_full)
            || (!new_full.ends_with(active_suffix)
                && old_chars[prefix..].iter().all(|c| matches!(c, ' ' | '\n'))
                && sentinel_tail_deletes(&old_full[prefix_bytes..], &new_full[prefix_bytes..])
                    .is_some()))
    {
        for _ in 0..del_count {
            let mut chord = active_mods.to_vec();
            chord.push(UnifiedKeyCode::Delete);
            actions.push(LiveImeAction::KeyCombo(chord));
        }
        return actions;
    }
    for _ in 0..del_count {
        let mut chord = active_mods.to_vec();
        chord.push(UnifiedKeyCode::Backspace);
        actions.push(LiveImeAction::KeyCombo(chord));
    }
    if !new_mid.is_empty() {
        actions.extend(diff_segment("", &new_mid, active_mods));
    }
    actions
}

fn diff_segment(
    old_seg: &str,
    new_seg: &str,
    active_mods: &[UnifiedKeyCode],
) -> Vec<LiveImeAction> {
    let old_chars: Vec<char> = old_seg.chars().collect();
    let new_chars: Vec<char> = new_seg.chars().collect();
    let common = old_chars
        .iter()
        .zip(new_chars.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let deletes = old_chars.len().saturating_sub(common);
    let added: String = new_chars[common..].iter().collect();

    let mut actions = Vec::new();
    for _ in 0..deletes {
        let mut chord = active_mods.to_vec();
        chord.push(UnifiedKeyCode::Backspace);
        actions.push(LiveImeAction::KeyCombo(chord));
    }

    if !added.is_empty() {
        if added == "\n" || added == "\r\n" {
            let mut chord = active_mods.to_vec();
            chord.push(UnifiedKeyCode::Enter);
            actions.push(LiveImeAction::KeyCombo(chord));
        } else if !active_mods.is_empty()
            && added.chars().count() == 1
            && let Some(code) = ascii_char_to_key(added.chars().next().unwrap())
        {
            let mut chord = active_mods.to_vec();
            chord.push(code);
            actions.push(LiveImeAction::KeyCombo(chord));
        } else {
            actions.push(LiveImeAction::Text(added));
        }
    }
    actions
}

fn utf16_line_index(text: &str, utf16_offset: u32) -> usize {
    let mut units = 0u32;
    let mut line = 0usize;
    for ch in text.chars() {
        if units >= utf16_offset {
            break;
        }
        if ch == '\n' {
            line += 1;
        }
        units += ch.len_utf16() as u32;
    }
    line
}

fn ascii_char_to_key(ch: char) -> Option<UnifiedKeyCode> {
    use UnifiedKeyCode::*;
    Some(match ch.to_ascii_lowercase() {
        'a' => KeyA,
        'b' => KeyB,
        'c' => KeyC,
        'd' => KeyD,
        'e' => KeyE,
        'f' => KeyF,
        'g' => KeyG,
        'h' => KeyH,
        'i' => KeyI,
        'j' => KeyJ,
        'k' => KeyK,
        'l' => KeyL,
        'm' => KeyM,
        'n' => KeyN,
        'o' => KeyO,
        'p' => KeyP,
        'q' => KeyQ,
        'r' => KeyR,
        's' => KeyS,
        't' => KeyT,
        'u' => KeyU,
        'v' => KeyV,
        'w' => KeyW,
        'x' => KeyX,
        'y' => KeyY,
        'z' => KeyZ,
        '0' => Digit0,
        '1' => Digit1,
        '2' => Digit2,
        '3' => Digit3,
        '4' => Digit4,
        '5' => Digit5,
        '6' => Digit6,
        '7' => Digit7,
        '8' => Digit8,
        '9' => Digit9,
        ' ' => Space,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_ime_handles_cjk_composition_backspace_without_paste_and_keyboard_arrows() {
        let mut ime = MobileLiveImeState::default();

        // Direct English typing inside the 3-line sentinel grid
        let r = ime.on_change("  \n a \n  ", &[]);
        assert_eq!(r.actions, vec![LiveImeAction::Text("a".into())]);
        assert_eq!(r.reset_text, None);
        assert_eq!(ime.expected_caret(), 5);

        // Backspace deletes 'a'
        let r = ime.on_change("  \n  \n  ", &[]);
        assert_eq!(
            r.actions,
            vec![LiveImeAction::KeyCombo(vec![UnifiedKeyCode::Backspace])]
        );
        assert_eq!(r.reset_text, None);
        assert_eq!(ime.expected_caret(), 4);

        // Repeated Backspace eats into leading sentinel space -> emits Backspace + requests grid reset
        let r = ime.on_change("  \n \n  ", &[]);
        assert_eq!(
            r.actions,
            vec![LiveImeAction::KeyCombo(vec![UnifiedKeyCode::Backspace])]
        );
        let reset1 = r.reset_text.expect("must supply reset grid");
        // Native `insert_text(reset_text)` reports `on_change(reset_text)` -> clears reset with ZERO paste!
        let r = ime.on_change(reset1, &[]);
        assert!(r.actions.is_empty(), "grid reset must never re-send/paste text");

        // Long text > 16 chars resets cleanly and subsequent Backspace NEVER pastes!
        let r = ime.on_change("  \n abcdefghijklmnopq \n   ", &[]);
        assert_eq!(
            r.actions,
            vec![LiveImeAction::Text("abcdefghijklmnopq".into())]
        );
        let reset2 = r.reset_text.expect("must supply reset grid");
        let r = ime.on_change(reset2, &[]);
        assert!(r.actions.is_empty());
        let r = ime.on_change("  \n \n  ", &[]);
        assert_eq!(
            r.actions,
            vec![LiveImeAction::KeyCombo(vec![UnifiedKeyCode::Backspace])]
        );
        let reset3 = r.reset_text.expect("must supply reset grid");
        let _ = ime.on_change(reset3, &[]);

        // Built-in Android keyboard Left / Right / Up / Down arrow detection via selection change
        let g = ime.edit_gen();
        assert_eq!(
            ime.resolve_selection_arrow(g, Selection { start: 3, end: 3 }, &[]),
            Some((LiveImeAction::KeyCombo(vec![UnifiedKeyCode::ArrowLeft]), 4))
        );
        assert_eq!(
            ime.resolve_selection_arrow(g, Selection { start: 5, end: 5 }, &[]),
            Some((LiveImeAction::KeyCombo(vec![UnifiedKeyCode::ArrowRight]), 4))
        );
        assert_eq!(
            ime.resolve_selection_arrow(g, Selection { start: 1, end: 1 }, &[]),
            Some((LiveImeAction::KeyCombo(vec![UnifiedKeyCode::ArrowUp]), 4))
        );
        assert_eq!(
            ime.resolve_selection_arrow(g, Selection { start: 7, end: 7 }, &[]),
            Some((LiveImeAction::KeyCombo(vec![UnifiedKeyCode::ArrowDown]), 4))
        );
        // Shift + ArrowLeft preserves latched modifier!
        assert_eq!(
            ime.resolve_selection_arrow(
                g,
                Selection { start: 3, end: 3 },
                &[UnifiedKeyCode::ShiftLeft]
            ),
            Some((
                LiveImeAction::KeyCombo(vec![
                    UnifiedKeyCode::ShiftLeft,
                    UnifiedKeyCode::ArrowLeft,
                ]),
                4
            ))
        );

        // Selection change superseded by a text edit (`edit_gen` advanced) must NOT emit a stray arrow!
        let stale_gen = ime.edit_gen();
        let _ = ime.on_change("  \n x \n  ", &[]);
        assert_eq!(
            ime.resolve_selection_arrow(stale_gen, Selection { start: 5, end: 5 }, &[]),
            None
        );
        let _ = ime.on_change("  \n  \n  ", &[]);

        // Chinese Pinyin composition: buffered while composing, flushed cleanly on commit!
        let r = ime.on_composition_change(true, &[]);
        assert!(r.actions.is_empty());
        let r = ime.on_change("  \n nihao \n  ", &[]);
        assert!(r.actions.is_empty(), "must not send intermediate Pinyin");
        let r = ime.on_change("  \n 你好 \n  ", &[]);
        assert!(r.actions.is_empty());
        let r = ime.on_composition_change(false, &[]);
        assert_eq!(r.actions, vec![LiveImeAction::Text("你好".into())]);

        // Active virtual Ctrl modifier + typing 'c' sends Ctrl+C!
        let r = ime.on_change("  \n 你好c \n  ", &[UnifiedKeyCode::ControlLeft]);
        assert_eq!(
            r.actions,
            vec![LiveImeAction::KeyCombo(vec![
                UnifiedKeyCode::ControlLeft,
                UnifiedKeyCode::KeyC,
            ])]
        );
    }

    #[test]
    fn live_ime_enter_emits_only_via_submit_and_resets_safely_under_races() {
        let mut ime = MobileLiveImeState::default();

        // Android InputBox fires both `on_key_press("Enter")` and `on_submit` for every Enter;
        // `on_key_press("Enter")` must be ignored so Enter is emitted exactly once.
        assert!(ime.on_key_press("Enter", &[]).is_empty());
        assert!(
            ime.on_key_press("Enter", &[UnifiedKeyCode::ControlLeft])
                .is_empty()
        );
        let before_submit_gen = ime.edit_gen();
        ime.on_submit();
        assert_ne!(ime.edit_gen(), before_submit_gen);

        // Rapid double-Backspace across sentinel before the first reset lands:
        // must emit exactly 1 + 1 = 2 Backspaces and queue ONLY ONE native reset batch.
        let r1 = ime.on_change("  \n \n  ", &[]);
        assert_eq!(
            r1.actions,
            vec![LiveImeAction::KeyCombo(vec![UnifiedKeyCode::Backspace])]
        );
        let reset1 = r1.reset_text.expect("must supply reset grid");

        let r2 = ime.on_change("  \n\n  ", &[]);
        assert_eq!(
            r2.actions,
            vec![LiveImeAction::KeyCombo(vec![UnifiedKeyCode::Backspace])]
        );
        assert_eq!(
            r2.reset_text, None,
            "overlapping reset must not queue a second batch"
        );

        let r3 = ime.on_change(reset1, &[]);
        assert!(r3.actions.is_empty());
        assert_eq!(r3.reset_text, None);

        // Typing 'z' while a >16-char reset is in flight emits ONLY "z" (no re-send, no second reset).
        let r4 = ime.on_change("  \n abcdefghijklmnopq \n   ", &[]);
        assert_eq!(
            r4.actions,
            vec![LiveImeAction::Text("abcdefghijklmnopq".into())]
        );
        let reset2 = r4.reset_text.expect("must supply reset grid");

        let r5 = ime.on_change("  \n abcdefghijklmnopqz \n   ", &[]);
        assert_eq!(r5.actions, vec![LiveImeAction::Text("z".into())]);
        assert_eq!(r5.reset_text, None);

        let r6 = ime.on_change(reset2, &[]);
        assert!(r6.actions.is_empty());

        // Even if a stale character somehow remains after the active grid, sentinel chars must not leak.
        let r7 = ime.on_change("  \n  \n  z", &[]);
        assert_eq!(r7.actions, vec![LiveImeAction::Text("z".into())]);
        let reset3 = r7.reset_text.expect("must supply reset grid");
        let r8 = ime.on_change(reset3, &[]);
        assert!(r8.actions.is_empty());

        // Real cursor-position forward Delete after `a` (`"  \n a| \n   "` -> `"  \n a\n   "`),
        // followed by a second Delete while reset is pending (`"  \n a\n   "` -> `"  \n a   "`).
        assert!(ime.on_change("  \n a \n   ", &[]).actions == vec![LiveImeAction::Text("a".into())]);
        let r9 = ime.on_change("  \n a\n   ", &[]);
        assert_eq!(
            r9.actions,
            vec![LiveImeAction::KeyCombo(vec![UnifiedKeyCode::Delete])]
        );
        let reset4 = r9.reset_text.expect("must supply reset grid");
        let r10 = ime.on_change("  \n a   ", &[]);
        assert_eq!(
            r10.actions,
            vec![LiveImeAction::KeyCombo(vec![UnifiedKeyCode::Delete])]
        );
        assert_eq!(r10.reset_text, None);
        assert!(ime.on_change(reset4, &[]).actions.is_empty());
    }

    #[test]
    fn live_ime_reset_echo_during_composition_and_expiry_fallback() {
        let mut ime = MobileLiveImeState::default();

        // Trigger a >16-char reset, then start Pinyin composition BEFORE the reset echo lands.
        let r = ime.on_change("  \n abcdefghijklmnopq \n  ", &[]);
        assert_eq!(
            r.actions,
            vec![LiveImeAction::Text("abcdefghijklmnopq".into())]
        );
        let reset_text = r.reset_text.expect("must supply reset grid");
        assert!(ime.on_composition_change(true, &[]).actions.is_empty());

        // Delayed reset echo arrives mid-composition: must clear `pending_reset` immediately.
        let echo = ime.on_change(reset_text, &[]);
        assert!(echo.actions.is_empty());
        assert!(ime.on_change("  \n ni \n   ", &[]).actions.is_empty());
        assert!(ime.on_change("  \n 你 \n   ", &[]).actions.is_empty());
        let commit = ime.on_composition_change(false, &[]);
        assert_eq!(
            commit.actions,
            vec![LiveImeAction::Text("你".into())],
            "must emit zero spurious Backspaces after reset echo landed during composition"
        );

        // Selection arrows must work immediately afterward (`pending_reset` is not stuck).
        let g = ime.edit_gen();
        assert_eq!(
            ime.resolve_selection_arrow(g, Selection { start: 4, end: 4 }, &[]),
            Some((LiveImeAction::KeyCombo(vec![UnifiedKeyCode::ArrowLeft]), 5))
        );

        // Dropped reset echo expires safely via `expire_pending_reset`, unlocking arrows and
        // swallowing a very late reset echo with zero spurious Backspaces.
        let r2 = ime.on_change("  \n abcdefghijklmnopqr \n   ", &[]);
        let late_reset = r2.reset_text.expect("must supply reset grid");
        let reset_gen = ime.reset_gen();
        assert!(ime.expire_pending_reset(reset_gen));
        let g2 = ime.edit_gen();
        assert!(
            ime.resolve_selection_arrow(g2, Selection { start: 4, end: 4 }, &[])
                .is_some(),
            "expired pending_reset must unblock selection arrows"
        );
        let late = ime.on_change(late_reset, &[]);
        assert!(
            late.actions.is_empty(),
            "very late reset echo must not emit spurious Backspaces; got {:?}",
            late.actions
        );
    }

    #[test]
    fn live_ime_backspace_into_sentinel_then_space_not_swallowed() {
        let mut ime = MobileLiveImeState::default();

        // Backspace into leading sentinel space on resting `IME_GRID`.
        let r1 = ime.on_change("  \n \n  ", &[]);
        assert_eq!(
            r1.actions,
            vec![LiveImeAction::KeyCombo(vec![UnifiedKeyCode::Backspace])]
        );
        let reset1 = r1.reset_text.expect("must supply alternating reset grid");
        assert_ne!(reset1, IME_GRID);

        // User presses Space before the reset arrives -> produces `IME_GRID`, must NOT be swallowed.
        let r_space = ime.on_change(IME_GRID, &[]);
        assert_eq!(r_space.actions, vec![LiveImeAction::Text(" ".into())]);
        assert_eq!(r_space.reset_text, None);

        // Alternating reset echo finally lands -> zero actions, clean state.
        let r_echo = ime.on_change(reset1, &[]);
        assert!(r_echo.actions.is_empty());

        // Repeat from `IME_GRID_ALT`: Backspace into sentinel + Space must also not be swallowed.
        let r2 = ime.on_change("  \n \n   ", &[]);
        assert_eq!(
            r2.actions,
            vec![LiveImeAction::KeyCombo(vec![UnifiedKeyCode::Backspace])]
        );
        let reset2 = r2.reset_text.expect("must cycle back to IME_GRID");
        assert_eq!(reset2, IME_GRID);
        let r_space2 = ime.on_change("  \n  \n   ", &[]);
        assert_eq!(r_space2.actions, vec![LiveImeAction::Text(" ".into())]);
        assert!(ime.on_change(reset2, &[]).actions.is_empty());
    }

    #[test]
    fn live_ime_forward_delete_at_end_of_middle_segment() {
        let mut ime = MobileLiveImeState::default();

        assert_eq!(
            ime.on_change("  \n a \n  ", &[]).actions,
            vec![LiveImeAction::Text("a".into())]
        );
        // Cursor at `"  \n a| \n  "` pressing forward Delete removes the space before `\n`.
        let r = ime.on_change("  \n a\n  ", &[]);
        assert_eq!(
            r.actions,
            vec![LiveImeAction::KeyCombo(vec![UnifiedKeyCode::Delete])]
        );
        let reset_text = r.reset_text.expect("must supply reset grid");
        assert!(ime.on_change(reset_text, &[]).actions.is_empty());

        // Backspace on a trailing space inside line 2 (while sentinel suffix remains intact)
        // during `pending_reset` must still emit Backspace, not Delete.
        let r_long = ime.on_change("  \n a                 \n   ", &[]);
        assert!(r_long.reset_text.is_some());
        let r_bs = ime.on_change("  \n a                \n   ", &[]);
        assert_eq!(
            r_bs.actions,
            vec![LiveImeAction::KeyCombo(vec![UnifiedKeyCode::Backspace])]
        );
        assert!(ime.on_change(r_long.reset_text.unwrap(), &[]).actions.is_empty());
    }

    #[test]
    fn expire_pending_reset_deferred_during_composition_flushes_on_commit() {
        let mut ime = MobileLiveImeState::default();

        // Trigger a reset without echoing it back.
        let r1 = ime.on_change("  \n \n  ", &[]);
        assert!(r1.reset_text.is_some());
        let reset_gen = ime.reset_gen();

        // Start CJK composition before the 800ms timeout fires.
        ime.on_composition_change(true, &[]);
        assert!(!ime.expire_pending_reset(reset_gen));

        // Commit text and end composition: deferred expiry must clear `pending_reset`
        // so selection arrows immediately become functional again.
        ime.on_change("  \n 好 \n  ", &[]);
        let _ = ime.on_composition_change(false, &[]);
        assert!(
            !ime.pending_reset,
            "deferred pending_reset expiration must complete when composition ends"
        );
    }
}
