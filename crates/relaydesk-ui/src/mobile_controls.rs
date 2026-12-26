//! Android RustDesk-style Mouse Mode gesture engine, 2-state live IME controller
//! (Input Active vs Input Inactive), floating virtual mouse wheel/buttons,
//! top shortcut key bar, bottom action bar, and Mouse Mode gesture guide.

use crate::icons::{Icon, icon_view};
use crate::state::{AppState, SessionTab, TerminalMode};
use crate::theme::{Palette, WEIGHT_HEADING, WEIGHT_REGULAR, action_btn};
use nsh_core::{TouchEvent, TouchPhase, prelude::*};
use relaydesk_proto::{ControlMsg, MouseButton as ProtoMouseButton, UnifiedKeyCode};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

// ---------------------------------------------------------------------------
// 1. Pure Rust Mouse Mode Touch Gesture State Machine (100% unit-testable)
// ---------------------------------------------------------------------------

/// Simplified touch sample extracted from NSH's [`TouchEvent`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TouchSample {
    pub id: u32,
    pub x: f32,
    pub y: f32,
    pub changed: bool,
}

/// Logical actions produced by [`MobileMouseGestureState`] in RustDesk Mouse Mode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MobileGestureAction {
    /// Update local cursor indicator AND send remote cursor movement.
    MoveCursor { x_norm: f32, y_norm: f32 },
    /// Press or release a remote mouse button at the current virtual cursor.
    MouseButton {
        button: ProtoMouseButton,
        down: bool,
    },
    /// Send remote scroll wheel delta (`dy > 0` scrolls up, `dy < 0` scrolls down).
    MouseWheel { dx: f32, dy: f32 },
    /// Pinch-zoom and/or two-finger pan the local remote-desktop viewport.
    ZoomPan {
        scale_factor: f32,
        pan_dx: f32,
        pan_dy: f32,
    },
}

const TAP_MOVE_SLOP: f32 = 7.5;
const DOUBLE_TAP_MAX_MS: f64 = 320.0;
const DOUBLE_TAP_MAX_DIST: f32 = 30.0;
const LONG_PRESS_MIN_MS: f64 = 420.0;
const TWO_FINGER_TAP_MAX_MS: f64 = 340.0;
const THREE_FINGER_SCROLL_STEP: f32 = 12.0;

/// Pure RustDesk-style Android **Mouse Mode** gesture recognizer:
/// - 1-finger slide -> relative cursor move (zoom-aware sensitivity; never teleports cursor)
/// - 1-finger tap -> left click at current virtual cursor
/// - 1-finger long press -> right click at current virtual cursor
/// - Double-tap & drag -> left button hold-drag (text selection / window drag)
/// - Quick double-tap (no drag) -> left double-click
/// - 2-finger pinch & move -> zoom canvas & pan canvas
/// - 2-finger quick tap -> right click at current virtual cursor
/// - 3-finger vertical drag -> remote mouse wheel scroll
pub struct MobileMouseGestureState {
    pub virtual_cursor: (f32, f32),
    active_count: usize,
    max_fingers: usize,
    down_pos: (f32, f32),
    last_pos: (f32, f32),
    down_ts: f64,
    moved: bool,
    long_press_fired: bool,
    pending_double_tap: bool,
    hold_drag_active: bool,
    last_single_tap: Option<(f64, (f32, f32))>,

    two_down_ts: f64,
    two_start_center: (f32, f32),
    two_start_dist: f32,
    last_two_center: (f32, f32),
    last_two_dist: f32,
    two_moved: bool,

    last_three_y: f32,
    three_scroll_accum: f32,
}

impl Default for MobileMouseGestureState {
    fn default() -> Self {
        Self {
            virtual_cursor: (0.5, 0.5),
            active_count: 0,
            max_fingers: 0,
            down_pos: (0.0, 0.0),
            last_pos: (0.0, 0.0),
            down_ts: 0.0,
            moved: false,
            long_press_fired: false,
            pending_double_tap: false,
            hold_drag_active: false,
            last_single_tap: None,
            two_down_ts: 0.0,
            two_start_center: (0.0, 0.0),
            two_start_dist: 1.0,
            last_two_center: (0.0, 0.0),
            last_two_dist: 1.0,
            two_moved: false,
            last_three_y: 0.0,
            three_scroll_accum: 0.0,
        }
    }
}

impl MobileMouseGestureState {
    pub fn on_touch(
        &mut self,
        phase: TouchPhase,
        timestamp_ms: f64,
        points: &[TouchSample],
        canvas_size: (f32, f32),
        zoom: f32,
        out: &mut Vec<MobileGestureAction>,
    ) {
        match phase {
            TouchPhase::Start => {
                let count = points.len();
                self.active_count = count;
                if count > self.max_fingers {
                    self.max_fingers = count;
                }
                if count == 1 {
                    let p = (points[0].x, points[0].y);
                    self.down_pos = p;
                    self.last_pos = p;
                    self.down_ts = timestamp_ms;
                    self.moved = false;
                    self.long_press_fired = false;
                    self.hold_drag_active = false;
                    self.pending_double_tap = self
                        .last_single_tap
                        .is_some_and(|(prev_ts, prev_pos)| {
                            (timestamp_ms - prev_ts).abs() <= DOUBLE_TAP_MAX_MS
                                && (p.0 - prev_pos.0).hypot(p.1 - prev_pos.1) <= DOUBLE_TAP_MAX_DIST
                        });
                } else if count == 2 {
                    self.release_hold_drag_if_active(out);
                    self.last_single_tap = None;
                    let (center, dist) = two_finger_metrics(points[0], points[1]);
                    self.two_down_ts = timestamp_ms;
                    self.two_start_center = center;
                    self.two_start_dist = dist;
                    self.last_two_center = center;
                    self.last_two_dist = dist;
                    self.two_moved = false;
                } else if count >= 3 {
                    self.release_hold_drag_if_active(out);
                    self.last_single_tap = None;
                    self.last_three_y = avg_y(points);
                    self.three_scroll_accum = 0.0;
                }
            }
            TouchPhase::Move => {
                let count = points.len();
                self.active_count = count;
                if count > self.max_fingers {
                    self.max_fingers = count;
                }
                if count >= 3 {
                    let y = avg_y(points);
                    let dy = y - self.last_three_y;
                    self.last_three_y = y;
                    self.three_scroll_accum += dy;
                    if self.three_scroll_accum.abs() >= THREE_FINGER_SCROLL_STEP {
                        let wheel = self.three_scroll_accum * 4.5;
                        self.three_scroll_accum = 0.0;
                        out.push(MobileGestureAction::MouseWheel { dx: 0.0, dy: wheel });
                    }
                } else if count == 2 && self.max_fingers == 2 {
                    let (center, dist) = two_finger_metrics(points[0], points[1]);
                    let dx = center.0 - self.last_two_center.0;
                    let dy = center.1 - self.last_two_center.1;
                    let scale_factor = (dist / self.last_two_dist.max(1.0)).clamp(0.82, 1.22);

                    if (center.0 - self.two_start_center.0).hypot(center.1 - self.two_start_center.1)
                        > 8.0
                        || (dist - self.two_start_dist).abs() > 10.0
                    {
                        self.two_moved = true;
                    }
                    if self.two_moved {
                        out.push(MobileGestureAction::ZoomPan {
                            scale_factor,
                            pan_dx: dx,
                            pan_dy: dy,
                        });
                    }
                    self.last_two_center = center;
                    self.last_two_dist = dist;
                } else if count == 1 && self.max_fingers == 1 && !self.long_press_fired {
                    let p = (points[0].x, points[0].y);
                    let dx = p.0 - self.last_pos.0;
                    let dy = p.1 - self.last_pos.1;
                    if !self.moved
                        && (p.0 - self.down_pos.0).hypot(p.1 - self.down_pos.1) > TAP_MOVE_SLOP
                    {
                        self.moved = true;
                        if self.pending_double_tap && !self.hold_drag_active {
                            self.hold_drag_active = true;
                            out.push(MobileGestureAction::MoveCursor {
                                x_norm: self.virtual_cursor.0,
                                y_norm: self.virtual_cursor.1,
                            });
                            out.push(MobileGestureAction::MouseButton {
                                button: ProtoMouseButton::Left,
                                down: true,
                            });
                        }
                    }
                    if self.moved {
                        let (cw, ch) = (canvas_size.0.max(1.0), canvas_size.1.max(1.0));
                        let sens = 1.35 / zoom.max(1.0);
                        let nx = (self.virtual_cursor.0 + dx / cw * sens).clamp(0.0, 1.0);
                        let ny = (self.virtual_cursor.1 + dy / ch * sens).clamp(0.0, 1.0);
                        self.virtual_cursor = (nx, ny);
                        out.push(MobileGestureAction::MoveCursor {
                            x_norm: nx,
                            y_norm: ny,
                        });
                    }
                    self.last_pos = p;
                }
            }
            TouchPhase::End => {
                // On Android `TouchTracker.java`, `TouchPhase::End` still includes the lifted
                // finger with `changed == true`.
                let remaining: Vec<TouchSample> =
                    points.iter().copied().filter(|p| !p.changed).collect();
                self.active_count = remaining.len();

                if remaining.is_empty() {
                    if self.max_fingers == 1 {
                        if self.hold_drag_active {
                            self.release_hold_drag_if_active(out);
                            self.last_single_tap = None;
                        } else if !self.moved && !self.long_press_fired {
                            if (timestamp_ms - self.down_ts) >= LONG_PRESS_MIN_MS
                                && !self.pending_double_tap
                            {
                                self.emit_click(ProtoMouseButton::Right, out);
                                self.last_single_tap = None;
                            } else {
                                self.emit_click(ProtoMouseButton::Left, out);
                                if self.pending_double_tap {
                                    self.last_single_tap = None;
                                } else {
                                    self.last_single_tap = Some((timestamp_ms, self.down_pos));
                                }
                            }
                        } else if self.moved {
                            self.last_single_tap = None;
                        }
                    } else if self.max_fingers == 2
                        && !self.two_moved
                        && (timestamp_ms - self.two_down_ts) <= TWO_FINGER_TAP_MAX_MS
                    {
                        self.emit_click(ProtoMouseButton::Right, out);
                    }
                    self.reset_gesture_cycle();
                } else if remaining.len() == 2 && self.max_fingers == 2 {
                    let (center, dist) = two_finger_metrics(remaining[0], remaining[1]);
                    self.last_two_center = center;
                    self.last_two_dist = dist;
                }
            }
            TouchPhase::Cancel => {
                self.release_hold_drag_if_active(out);
                self.last_single_tap = None;
                self.reset_gesture_cycle();
            }
        }
    }

    /// Invoked by NSH's native `on_long_press`: triggers a right click at the current
    /// virtual cursor position (never teleports the cursor to the finger).
    pub fn on_long_press(&mut self, out: &mut Vec<MobileGestureAction>) {
        if self.active_count == 1
            && self.max_fingers == 1
            && !self.moved
            && !self.hold_drag_active
            && !self.long_press_fired
            && !self.pending_double_tap
        {
            self.long_press_fired = true;
            self.last_single_tap = None;
            self.emit_click(ProtoMouseButton::Right, out);
        }
    }

    fn emit_click(&self, button: ProtoMouseButton, out: &mut Vec<MobileGestureAction>) {
        out.push(MobileGestureAction::MoveCursor {
            x_norm: self.virtual_cursor.0,
            y_norm: self.virtual_cursor.1,
        });
        out.push(MobileGestureAction::MouseButton { button, down: true });
        out.push(MobileGestureAction::MouseButton {
            button,
            down: false,
        });
    }

    fn release_hold_drag_if_active(&mut self, out: &mut Vec<MobileGestureAction>) {
        if self.hold_drag_active {
            self.hold_drag_active = false;
            out.push(MobileGestureAction::MouseButton {
                button: ProtoMouseButton::Left,
                down: false,
            });
        }
    }

    fn reset_gesture_cycle(&mut self) {
        self.active_count = 0;
        self.max_fingers = 0;
        self.moved = false;
        self.long_press_fired = false;
        self.pending_double_tap = false;
        self.hold_drag_active = false;
        self.two_moved = false;
        self.three_scroll_accum = 0.0;
    }
}

fn two_finger_metrics(a: TouchSample, b: TouchSample) -> ((f32, f32), f32) {
    let center = ((a.x + b.x) * 0.5, (a.y + b.y) * 0.5);
    let dist = (b.x - a.x).hypot(b.y - a.y).max(1.0);
    (center, dist)
}

fn avg_y(points: &[TouchSample]) -> f32 {
    if points.is_empty() {
        return 0.0;
    }
    points.iter().map(|p| p.y).sum::<f32>() / (points.len() as f32)
}

// ---------------------------------------------------------------------------
// 2. Pure Rust Live Android IME Engine (Active Input State)
// ---------------------------------------------------------------------------

pub const IME_SENTINEL: &str = "1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveImeAction {
    Text(String),
    KeyCombo(Vec<UnifiedKeyCode>),
}

/// Sentinel-based live IME text diff engine for Android soft keyboards:
/// - Buffers Pinyin/CJK pre-edit while `composing == true` and flushes committed text
///   the moment composition finishes (`on_composition_change(composing = false)`).
/// - Sends Backspace reliably on every Android IME by keeping sentinel `"1"` in the input.
/// - Combines single ASCII keystrokes with any active virtual modifiers (`Ctrl`/`Alt`/`Shift`/`Win`).
pub struct MobileLiveImeState {
    composing: bool,
    last_committed: String,
    latest_text: String,
}

impl Default for MobileLiveImeState {
    fn default() -> Self {
        Self {
            composing: false,
            last_committed: IME_SENTINEL.to_string(),
            latest_text: IME_SENTINEL.to_string(),
        }
    }
}

impl MobileLiveImeState {
    pub fn reset(&mut self) {
        self.composing = false;
        self.last_committed = IME_SENTINEL.to_string();
        self.latest_text = IME_SENTINEL.to_string();
    }

    /// Returns `(actions, optional_new_input_value_to_reset_sentinel)`.
    pub fn on_change(
        &mut self,
        new_text: &str,
        active_mods: &[UnifiedKeyCode],
    ) -> (Vec<LiveImeAction>, Option<String>) {
        self.latest_text = new_text.to_string();
        if self.composing {
            return (Vec::new(), None);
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
    ) -> (Vec<LiveImeAction>, Option<String>) {
        self.composing = composing;
        if !composing {
            let latest = self.latest_text.clone();
            return self.flush_diff(&latest, active_mods);
        }
        (Vec::new(), None)
    }

    /// Invoked on hardware/soft `on_key_press` (`"Enter"`, `"Backspace"`).
    pub fn on_key_press(
        &mut self,
        key: &str,
        active_mods: &[UnifiedKeyCode],
    ) -> Vec<LiveImeAction> {
        if self.composing {
            return Vec::new();
        }
        match key {
            "Enter" => {
                let mut chord = active_mods.to_vec();
                chord.push(UnifiedKeyCode::Enter);
                vec![LiveImeAction::KeyCombo(chord)]
            }
            "Backspace" if self.latest_text.is_empty() => {
                let mut chord = active_mods.to_vec();
                chord.push(UnifiedKeyCode::Backspace);
                vec![LiveImeAction::KeyCombo(chord)]
            }
            _ => Vec::new(),
        }
    }

    fn flush_diff(
        &mut self,
        new_text: &str,
        active_mods: &[UnifiedKeyCode],
    ) -> (Vec<LiveImeAction>, Option<String>) {
        if new_text == self.last_committed {
            return (Vec::new(), None);
        }
        let old_chars: Vec<char> = self.last_committed.chars().collect();
        let new_chars: Vec<char> = new_text.chars().collect();

        // If the IME replaced our leading sentinel entirely (e.g. clipboard paste), treat old as empty.
        let (deletes, added): (usize, String) = if old_chars.first() == Some(&'1')
            && !new_chars.is_empty()
            && new_chars.first() != Some(&'1')
        {
            (0, new_text.to_string())
        } else {
            let common = old_chars
                .iter()
                .zip(new_chars.iter())
                .take_while(|(a, b)| a == b)
                .count();
            let del = old_chars.len().saturating_sub(common);
            let add: String = new_chars[common..].iter().collect();
            (del, add)
        };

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

        // Keep buffer short with sentinel `"1"` so Backspace always has a character to delete.
        let need_reset = new_text.is_empty()
            || !new_text.starts_with(IME_SENTINEL)
            || new_text.chars().count() > 12;
        if need_reset {
            self.last_committed = IME_SENTINEL.to_string();
            self.latest_text = IME_SENTINEL.to_string();
            (actions, Some(IME_SENTINEL.to_string()))
        } else {
            self.last_committed = new_text.to_string();
            (actions, None)
        }
    }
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

// ---------------------------------------------------------------------------
// 3. Helper to collect & consume virtual modifier keys
// ---------------------------------------------------------------------------

fn active_virtual_mods(tab: &SessionTab) -> Vec<UnifiedKeyCode> {
    let mut mods = Vec::new();
    if tab.virtual_ctrl.get_untracked() {
        mods.push(UnifiedKeyCode::ControlLeft);
    }
    if tab.virtual_alt.get_untracked() {
        mods.push(UnifiedKeyCode::AltLeft);
    }
    if tab.virtual_shift.get_untracked() {
        mods.push(UnifiedKeyCode::ShiftLeft);
    }
    if tab.virtual_meta.get_untracked() {
        mods.push(UnifiedKeyCode::MetaLeft);
    }
    mods
}

fn clear_virtual_mods(tab: &SessionTab) {
    tab.virtual_ctrl.set(false);
    tab.virtual_alt.set(false);
    tab.virtual_shift.set(false);
    tab.virtual_meta.set(false);
}

fn send_with_virtual_mods(tab: &SessionTab, key: UnifiedKeyCode) {
    let mut chord = active_virtual_mods(tab);
    chord.push(key);
    tab.handle.send_key_combo(chord);
    clear_virtual_mods(tab);
}

pub fn activate_mobile_input(tab: &SessionTab) {
    tab.mobile_gesture_help.set(false);
    tab.mobile_more_menu.set(false);
    tab.mobile_ime_buf.set(IME_SENTINEL.to_string());
    tab.mobile_input_active.set(true);
}

pub fn deactivate_mobile_input(tab: &SessionTab) {
    tab.mobile_input_active.set(false);
    dismiss_keyboard();
}

// ---------------------------------------------------------------------------
// 4. Top Shortcut Bar + Live Android IME Strip (Input Active / Pinned)
// ---------------------------------------------------------------------------

/// Top dark translucent shortcut bar (matches RustDesk `img02.jpg`):
/// - Shown whenever **Input Active** (`mobile_input_active == true`) OR pinned (`📌`).
/// - When `mobile_input_active == true`, mounts an auto-focused live Android `input()`
///   so Gboard/Chinese IME streams directly into Windows without a "Send" button,
///   alongside a clear status pill (`输入已激活 · 键盘直输`) and one-tap `结束输入`.
pub fn mobile_shortcut_and_ime_bar(st: AppState, tab: SessionTab) -> impl IntoElement {
    let input_ref = element_ref();
    let ime_engine = Rc::new(RefCell::new(MobileLiveImeState::default()));

    let t_input_active = tab.clone();
    let t_bar = tab.clone();
    let st_bar = st.clone();

    let ime_change = Rc::clone(&ime_engine);
    let t_change = tab.clone();
    let ime_comp = Rc::clone(&ime_engine);
    let t_comp = tab.clone();
    let ime_key = Rc::clone(&ime_engine);
    let t_key = tab.clone();
    let t_sub = tab.clone();
    let ime_reset_eff = Rc::clone(&ime_engine);
    let t_eff = tab.clone();

    // Reset sentinel engine whenever Input Active turns on.
    effect(move || {
        if t_eff.mobile_input_active.get() {
            ime_reset_eff.borrow_mut().reset();
            t_eff.mobile_ime_buf.set(IME_SENTINEL.to_string());
            input_ref.focus();
        }
    });

    let apply_actions = |tab: &SessionTab, actions: Vec<LiveImeAction>, reset: Option<String>| {
        let mut consumed_mods = false;
        for act in actions {
            match act {
                LiveImeAction::Text(s) => tab.handle.send_text(s),
                LiveImeAction::KeyCombo(chord) => {
                    if chord.len() > 1 {
                        consumed_mods = true;
                    }
                    tab.handle.send_key_combo(chord);
                }
            }
        }
        if consumed_mods {
            clear_virtual_mods(tab);
        }
        if let Some(val) = reset {
            tab.mobile_ime_buf.set(val);
        }
    };

    view()
        .w_full()
        .pt_safe_area_plus(px(4.0))
        .pb(px(6.0))
        .px(px(6.0))
        .bg(rgba(0x090d16e0))
        .border_b_1()
        .border_color(rgba(0xffffff1a))
        // Live hidden/1pt Android soft-keyboard input (mounted ONLY in Input Active state so
        // keyboard automatically pops up on activate and dismisses cleanly on deactivate!)
        .child(when(
            move || t_input_active.mobile_input_active.get(),
            move || {
                let t_c = t_change.clone();
                let ic = Rc::clone(&ime_change);
                let t_cp = t_comp.clone();
                let icp = Rc::clone(&ime_comp);
                let t_k = t_key.clone();
                let ik = Rc::clone(&ime_key);
                let t_s = t_sub.clone();
                let buf_sig = t_change.mobile_ime_buf;
                view()
                    .w(px(1.0))
                    .h(px(1.0))
                    .opacity(0.01)
                    .overflow_hidden()
                    .child(
                        nsh_core::element::input()
                            .element_ref(&input_ref)
                            .w(px(1.0))
                            .h(px(1.0))
                            .value(move || buf_sig.get())
                            .selected_range((1, 1))
                            .auto_focus(true)
                            .submit_behavior(SubmitBehavior::Submit)
                            .on_change(move |txt: &str| {
                                let mods = active_virtual_mods(&t_c);
                                let (acts, reset) = ic.borrow_mut().on_change(txt, &mods);
                                apply_actions(&t_c, acts, reset);
                            })
                            .on_composition_change(move |c: &Composition| {
                                let mods = active_virtual_mods(&t_cp);
                                let (acts, reset) =
                                    icp.borrow_mut().on_composition_change(c.composing, &mods);
                                apply_actions(&t_cp, acts, reset);
                            })
                            .on_key_press(move |k: &str| {
                                let mods = active_virtual_mods(&t_k);
                                let acts = ik.borrow_mut().on_key_press(k, &mods);
                                apply_actions(&t_k, acts, None);
                            })
                            .on_submit(move |_: &str| {
                                send_with_virtual_mods(&t_s, UnifiedKeyCode::Enter);
                            }),
                    )
            },
        ))
        // Reactive shortcut keys & status strip
        .child(dynamic(move || {
            let tr = st_bar.tr();
            let input_active = t_bar.mobile_input_active.get();
            let ctrl = t_bar.virtual_ctrl.get();
            let alt = t_bar.virtual_alt.get();
            let shift = t_bar.virtual_shift.get();
            let meta = t_bar.virtual_meta.get();
            let fn_open = t_bar.mobile_keys_fn.get();
            let pinned = t_bar.mobile_keys_pinned.get();
            let more_open = t_bar.mobile_keys_more.get();

            let t_ctrl = t_bar.clone();
            let t_alt = t_bar.clone();
            let t_shift = t_bar.clone();
            let t_meta = t_bar.clone();
            let t_fn = t_bar.clone();
            let t_pin = t_bar.clone();
            let t_more = t_bar.clone();
            let t_exit = t_bar.clone();
            let t_clip = t_bar.clone();
            let app_owner = st_bar.app_owner;

            let key_pill = |label: &'static str, active: bool, on_tap: Box<dyn Fn()>| {
                view()
                    .px(px(10.0))
                    .h(px(32.0))
                    .rounded(px(7.0))
                    .bg(if active { rgb(0x2563eb) } else { rgba(0xffffff16) })
                    .items_center()
                    .justify_center()
                    .on_press(move |_: &PressEvent| on_tap())
                    .child(
                        text(label)
                            .text_size(px(13.0))
                            .font_weight(WEIGHT_REGULAR)
                            .text_color(rgb(0xf8fafc)),
                    )
            };

            let send_key = |code: UnifiedKeyCode| -> Box<dyn Fn()> {
                let t = t_bar.clone();
                Box::new(move || send_with_virtual_mods(&t, code))
            };

            let send_combo = |keys: Vec<UnifiedKeyCode>| -> Box<dyn Fn()> {
                let h = t_bar.handle.clone();
                Box::new(move || h.send_key_combo(keys.clone()))
            };

            let ref_reopen = input_ref;

            view()
                .gap_2()
                // Input-active indicator bar (makes Active vs Inactive Input unmistakable)
                .children(input_active.then(|| {
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .px(px(4.0))
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .px(px(8.0))
                                .h(px(26.0))
                                .rounded(px(999.0))
                                .bg(rgba(0x2563eb33))
                                .border_1()
                                .border_color(rgba(0x3b82f688))
                                .on_press(move |_: &PressEvent| ref_reopen.focus())
                                .child(icon_view(Icon::Keyboard, 13.0, "#93c5fd"))
                                .child(
                                    text(tr.mobile_input_active_badge())
                                        .text_size(px(11.5))
                                        .font_weight(WEIGHT_REGULAR)
                                        .text_color(rgb(0xdbeafe)),
                                ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .px(px(8.0))
                                        .h(px(26.0))
                                        .rounded(px(6.0))
                                        .bg(rgba(0xffffff18))
                                        .on_press(move |_: &PressEvent| {
                                            let h = t_clip.handle.clone();
                                            app_owner.run(|| {
                                                spawn(async move {
                                                    let txt = clipboard_text().await;
                                                    if !txt.is_empty() {
                                                        h.send_text(txt);
                                                    }
                                                });
                                            });
                                        })
                                        .child(icon_view(Icon::Clipboard, 13.0, "#e2e8f0"))
                                        .child(
                                            text(tr.send_clipboard())
                                                .text_size(px(11.5))
                                                .text_color(rgb(0xe2e8f0)),
                                        ),
                                )
                                .child(
                                    view()
                                        .px(px(10.0))
                                        .h(px(26.0))
                                        .rounded(px(6.0))
                                        .bg(rgb(0x2563eb))
                                        .items_center()
                                        .justify_center()
                                        .on_press(move |_: &PressEvent| {
                                            deactivate_mobile_input(&t_exit);
                                        })
                                        .child(
                                            text(tr.mobile_exit_input())
                                                .text_size(px(11.5))
                                                .font_weight(WEIGHT_HEADING)
                                                .text_color(rgb(0xffffff)),
                                        ),
                                ),
                        )
                }))
                // Row 1 (single horizontally scrollable strip — stays compact in landscape!)
                // Everyday keys immediately accessible without expanding anything:
                // Ctrl | Alt | Shift | Win | Esc | Tab | ← ↑ ↓ → | Ctrl+C | Ctrl+V | Del | Enter | Fn | Pin | ...
                .child(
                    scroll().horizontal().child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(key_pill(
                                "Ctrl",
                                ctrl,
                                Box::new(move || t_ctrl.virtual_ctrl.update(|v| *v = !*v)),
                            ))
                            .child(key_pill(
                                "Alt",
                                alt,
                                Box::new(move || t_alt.virtual_alt.update(|v| *v = !*v)),
                            ))
                            .child(key_pill(
                                "Shift",
                                shift,
                                Box::new(move || t_shift.virtual_shift.update(|v| *v = !*v)),
                            ))
                            .child(key_pill(
                                "Win",
                                meta,
                                Box::new(move || t_meta.virtual_meta.update(|v| *v = !*v)),
                            ))
                            .child(key_pill("Esc", false, send_key(UnifiedKeyCode::Escape)))
                            .child(key_pill("Tab", false, send_key(UnifiedKeyCode::Tab)))
                            .child(
                                view()
                                    .w(px(32.0))
                                    .h(px(32.0))
                                    .rounded(px(7.0))
                                    .bg(rgba(0xffffff16))
                                    .items_center()
                                    .justify_center()
                                    .on_press({
                                        let t = t_bar.clone();
                                        move |_: &PressEvent| {
                                            send_with_virtual_mods(&t, UnifiedKeyCode::ArrowLeft)
                                        }
                                    })
                                    .child(icon_view(Icon::ChevronLeft, 15.0, "#f8fafc")),
                            )
                            .child(
                                view()
                                    .w(px(32.0))
                                    .h(px(32.0))
                                    .rounded(px(7.0))
                                    .bg(rgba(0xffffff16))
                                    .items_center()
                                    .justify_center()
                                    .on_press({
                                        let t = t_bar.clone();
                                        move |_: &PressEvent| {
                                            send_with_virtual_mods(&t, UnifiedKeyCode::ArrowUp)
                                        }
                                    })
                                    .child(icon_view(Icon::ChevronUp, 15.0, "#f8fafc")),
                            )
                            .child(
                                view()
                                    .w(px(32.0))
                                    .h(px(32.0))
                                    .rounded(px(7.0))
                                    .bg(rgba(0xffffff16))
                                    .items_center()
                                    .justify_center()
                                    .on_press({
                                        let t = t_bar.clone();
                                        move |_: &PressEvent| {
                                            send_with_virtual_mods(&t, UnifiedKeyCode::ArrowDown)
                                        }
                                    })
                                    .child(icon_view(Icon::ChevronDown, 15.0, "#f8fafc")),
                            )
                            .child(
                                view()
                                    .w(px(32.0))
                                    .h(px(32.0))
                                    .rounded(px(7.0))
                                    .bg(rgba(0xffffff16))
                                    .items_center()
                                    .justify_center()
                                    .on_press({
                                        let t = t_bar.clone();
                                        move |_: &PressEvent| {
                                            send_with_virtual_mods(&t, UnifiedKeyCode::ArrowRight)
                                        }
                                    })
                                    .child(icon_view(Icon::ChevronRight, 15.0, "#f8fafc")),
                            )
                            .child(key_pill(
                                "Ctrl+C",
                                false,
                                send_combo(vec![UnifiedKeyCode::ControlLeft, UnifiedKeyCode::KeyC]),
                            ))
                            .child(key_pill(
                                "Ctrl+V",
                                false,
                                send_combo(vec![UnifiedKeyCode::ControlLeft, UnifiedKeyCode::KeyV]),
                            ))
                            .child(key_pill("Del", false, send_key(UnifiedKeyCode::Delete)))
                            .child(key_pill("Enter", false, send_key(UnifiedKeyCode::Enter)))
                            .child(key_pill(
                                "Fn",
                                fn_open,
                                Box::new(move || {
                                    let next = !t_fn.mobile_keys_fn.get_untracked();
                                    t_fn.mobile_keys_fn.set(next);
                                    if next {
                                        t_fn.mobile_keys_more.set(false);
                                    }
                                }),
                            ))
                            .child(
                                view()
                                    .w(px(32.0))
                                    .h(px(32.0))
                                    .rounded(px(7.0))
                                    .bg(if pinned {
                                        rgb(0x2563eb)
                                    } else {
                                        rgba(0xffffff16)
                                    })
                                    .items_center()
                                    .justify_center()
                                    .role(AccessibilityRole::Button)
                                    .label("固定快捷键栏")
                                    .on_press(move |_: &PressEvent| {
                                        t_pin.mobile_keys_pinned.update(|v| *v = !*v);
                                    })
                                    .child(icon_view(Icon::Pin, 14.0, "#f8fafc")),
                            )
                            .child(key_pill(
                                "...",
                                more_open,
                                Box::new(move || {
                                    let next = !t_more.mobile_keys_more.get_untracked();
                                    t_more.mobile_keys_more.set(next);
                                    if next {
                                        t_more.mobile_keys_fn.set(false);
                                    }
                                }),
                            )),
                    ),
                )
                // Optional Row 2a (1 single horizontal row): F1..F12
                .children(fn_open.then(|| {
                    let fkeys = [
                        ("F1", UnifiedKeyCode::F1),
                        ("F2", UnifiedKeyCode::F2),
                        ("F3", UnifiedKeyCode::F3),
                        ("F4", UnifiedKeyCode::F4),
                        ("F5", UnifiedKeyCode::F5),
                        ("F6", UnifiedKeyCode::F6),
                        ("F7", UnifiedKeyCode::F7),
                        ("F8", UnifiedKeyCode::F8),
                        ("F9", UnifiedKeyCode::F9),
                        ("F10", UnifiedKeyCode::F10),
                        ("F11", UnifiedKeyCode::F11),
                        ("F12", UnifiedKeyCode::F12),
                    ];
                    scroll().horizontal().child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .children(fkeys.into_iter().map(|(lbl, code)| {
                                key_pill(lbl, false, send_key(code))
                            })),
                    )
                }))
                // Optional Row 2b (1 single horizontal row so landscape remote screen stays visible!)
                .children(more_open.then(|| {
                    scroll().horizontal().child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(key_pill(
                                tr.mobile_key_home(),
                                false,
                                send_key(UnifiedKeyCode::Home),
                            ))
                            .child(key_pill("End", false, send_key(UnifiedKeyCode::End)))
                            .child(key_pill("Ins", false, send_key(UnifiedKeyCode::Insert)))
                            .child(key_pill("PgUp", false, send_key(UnifiedKeyCode::PageUp)))
                            .child(key_pill("PgDn", false, send_key(UnifiedKeyCode::PageDown)))
                            .child(key_pill(
                                "Ctrl+S",
                                false,
                                send_combo(vec![UnifiedKeyCode::ControlLeft, UnifiedKeyCode::KeyS]),
                            ))
                            .child(key_pill(
                                "Ctrl+A",
                                false,
                                send_combo(vec![UnifiedKeyCode::ControlLeft, UnifiedKeyCode::KeyA]),
                            ))
                            .child(key_pill(
                                "Ctrl+Z",
                                false,
                                send_combo(vec![UnifiedKeyCode::ControlLeft, UnifiedKeyCode::KeyZ]),
                            ))
                            .child(key_pill(
                                "Alt+Tab",
                                false,
                                send_combo(vec![UnifiedKeyCode::AltLeft, UnifiedKeyCode::Tab]),
                            ))
                            .child(key_pill(
                                "PrtScr",
                                false,
                                send_key(UnifiedKeyCode::PrintScreen),
                            ))
                            .child(key_pill(
                                "ScrollLock",
                                false,
                                send_key(UnifiedKeyCode::ScrollLock),
                            ))
                            .child(key_pill("Pause", false, send_key(UnifiedKeyCode::Pause)))
                            .child(key_pill(
                                "Menu",
                                false,
                                send_key(UnifiedKeyCode::ContextMenu),
                            )),
                    )
                }))
        }))
}

// ---------------------------------------------------------------------------
// 5. Floating Virtual Mouse Widgets (Right Scroll Capsule + Bottom L/R)
// ---------------------------------------------------------------------------

/// Right-edge RustDesk-style floating mouse wheel pill (`∧` / `≡` / `∨`) + bottom
/// translucent Left/Right click buttons (matches `img01.jpg` & `img02.jpg`).
/// Mounted as a sibling of `video_surface` so touches never bleed onto the canvas.
pub fn mobile_floating_virtual_mouse(st: AppState, tab: SessionTab) -> impl IntoElement {
    let up_active = signal(false);
    let mid_active = signal(false);
    let down_active = signal(false);
    let left_active = signal(false);
    let right_active = signal(false);

    let scroll_up_running = Arc::new(AtomicBool::new(false));
    let scroll_down_running = Arc::new(AtomicBool::new(false));
    let cleanup_up = Arc::clone(&scroll_up_running);
    let cleanup_down = Arc::clone(&scroll_down_running);
    cleanup(move || {
        cleanup_up.store(false, Ordering::Release);
        cleanup_down.store(false, Ordering::Release);
    });
    let mid_drag = Rc::new(RefCell::new((0.0f32, 0.0f32, false)));

    let app_owner = st.app_owner;
    let h_up = tab.handle.clone();
    let run_up = Arc::clone(&scroll_up_running);
    let h_down = tab.handle.clone();
    let run_down = Arc::clone(&scroll_down_running);
    let t_mid = tab.clone();
    let h_left = tab.handle.clone();
    let h_right = tab.handle.clone();
    let off_sig = tab.mobile_wheel_offset_y;
    let bounds_sig = tab.canvas_bounds;
    let t_wheel_vis = tab.clone();
    let t_lr_vis = tab.clone();

    view()
        .absolute()
        .inset_0()
        .pointer_events(PointerEvents::BoxNone)
        // Right-edge sleek translucent capsule wheel (`^` / `≡` / `v`), dynamically centered
        // for BOTH portrait and landscape screens (never clipped off-screen!).
        .child(when(
            move || t_wheel_vis.mobile_show_virtual_mouse.get(),
            move || {
                let h_u = h_up.clone();
                let r_u = Arc::clone(&run_up);
                let h_d = h_down.clone();
                let r_d = Arc::clone(&run_down);
                let tm = t_mid.clone();
                let md = Rc::clone(&mid_drag);
                view()
                    .absolute()
                    .right(px(10.0))
                    .top(move || {
                        let (_, ch) = bounds_sig.get();
                        let wheel_h = 126.0;
                        let center_y = ((ch - wheel_h) * 0.5).max(12.0);
                        let max_y = (ch - wheel_h - 12.0).max(12.0);
                        px((center_y + off_sig.get()).clamp(12.0, max_y))
                    })
                    .w(px(42.0))
                    .rounded(px(21.0))
                    .bg(rgba(0x0f172ab8))
                    .border_1()
                    .border_color(rgba(0xffffff38))
                    .shadow_lg()
                    .overflow_hidden()
                    // Scroll Up (`∧`, tap or hold for continuous scroll)
                    .child(
                        view()
                            .w_full()
                            .h(px(42.0))
                            .items_center()
                            .justify_center()
                            .bg(move || {
                                if up_active.get() {
                                    rgba(0x2563ebcc)
                                } else {
                                    rgba(0x00000000)
                                }
                            })
                            .border_b_1()
                            .border_color(rgba(0xffffff22))
                            .on_touch(move |ev: &TouchEvent| match ev.phase {
                                TouchPhase::Start => {
                                    up_active.set(true);
                                    if !r_u.swap(true, Ordering::AcqRel) {
                                        let h = h_u.clone();
                                        let flag = Arc::clone(&r_u);
                                        app_owner.run(|| {
                                            spawn(async move {
                                                while flag.load(Ordering::Acquire) {
                                                    h.send_control(ControlMsg::MouseWheel {
                                                        dx: 0.0,
                                                        dy: 120.0,
                                                    });
                                                    timer(Duration::from_millis(100)).await;
                                                }
                                            });
                                        });
                                    }
                                }
                                TouchPhase::End | TouchPhase::Cancel => {
                                    up_active.set(false);
                                    r_u.store(false, Ordering::Release);
                                }
                                TouchPhase::Move => {}
                            })
                            .child(icon_view(Icon::ChevronUp, 20.0, "#f1f5f9")),
                    )
                    // Middle grip (`≡`): quick tap = middle click, vertical drag = reposition pill
                    .child(
                        view()
                            .w_full()
                            .h(px(42.0))
                            .items_center()
                            .justify_center()
                            .bg(move || {
                                if mid_active.get() {
                                    rgba(0x2563ebcc)
                                } else {
                                    rgba(0x00000000)
                                }
                            })
                            .border_b_1()
                            .border_color(rgba(0xffffff22))
                            .on_touch(move |ev: &TouchEvent| {
                                let Some(pt) = ev.points.first() else {
                                    return;
                                };
                                let mut st_d = md.borrow_mut();
                                match ev.phase {
                                    TouchPhase::Start => {
                                        mid_active.set(true);
                                        *st_d = (pt.page.y.0, pt.page.y.0, false);
                                    }
                                    TouchPhase::Move => {
                                        let dy = pt.page.y.0 - st_d.1;
                                        if (pt.page.y.0 - st_d.0).abs() > 8.0 {
                                            st_d.2 = true;
                                        }
                                        if st_d.2 {
                                            let (_, ch) = tm.canvas_bounds.get_untracked();
                                            let limit = ((ch - 150.0) * 0.5).max(20.0);
                                            tm.mobile_wheel_offset_y.update(|y| {
                                                *y = (*y + dy).clamp(-limit, limit);
                                            });
                                        }
                                        st_d.1 = pt.page.y.0;
                                    }
                                    TouchPhase::End | TouchPhase::Cancel => {
                                        mid_active.set(false);
                                        if ev.phase == TouchPhase::End && !st_d.2 {
                                            tm.handle.send_control(ControlMsg::MouseButton {
                                                button: ProtoMouseButton::Middle,
                                                down: true,
                                            });
                                            tm.handle.send_control(ControlMsg::MouseButton {
                                                button: ProtoMouseButton::Middle,
                                                down: false,
                                            });
                                        }
                                        st_d.2 = false;
                                    }
                                }
                            })
                            .child(icon_view(Icon::Grip, 18.0, "#cbd5e1")),
                    )
                    // Scroll Down (`∨`, tap or hold for continuous scroll)
                    .child(
                        view()
                            .w_full()
                            .h(px(42.0))
                            .items_center()
                            .justify_center()
                            .bg(move || {
                                if down_active.get() {
                                    rgba(0x2563ebcc)
                                } else {
                                    rgba(0x00000000)
                                }
                            })
                            .on_touch(move |ev: &TouchEvent| match ev.phase {
                                TouchPhase::Start => {
                                    down_active.set(true);
                                    if !r_d.swap(true, Ordering::AcqRel) {
                                        let h = h_d.clone();
                                        let flag = Arc::clone(&r_d);
                                        app_owner.run(|| {
                                            spawn(async move {
                                                while flag.load(Ordering::Acquire) {
                                                    h.send_control(ControlMsg::MouseWheel {
                                                        dx: 0.0,
                                                        dy: -120.0,
                                                    });
                                                    timer(Duration::from_millis(100)).await;
                                                }
                                            });
                                        });
                                    }
                                }
                                TouchPhase::End | TouchPhase::Cancel => {
                                    down_active.set(false);
                                    r_d.store(false, Ordering::Release);
                                }
                                TouchPhase::Move => {}
                            })
                            .child(icon_view(Icon::ChevronDown, 20.0, "#f1f5f9")),
                    )
            },
        ))
        // Optional bottom-center floating L / R buttons (off by default to keep Windows taskbar unobstructed;
        // toggleable inside Mouse Mode sheet for one-handed hold-drag!)
        .child(when(
            move || {
                t_lr_vis.mobile_show_lr_buttons.get()
                    && !t_lr_vis.mobile_input_active.get()
                    && !t_lr_vis.mobile_gesture_help.get()
                    && !t_lr_vis.mobile_more_menu.get()
            },
            move || {
                let hl = h_left.clone();
                let hr = h_right.clone();
                view()
                    .absolute()
                    .bottom_0()
                    .pb_safe_area_plus(px(70.0))
                    .left_0()
                    .right_0()
                    .items_center()
                    .pointer_events(PointerEvents::BoxNone)
                    .child(
                        view()
                            .flex_row()
                            .gap(px(24.0))
                            .pointer_events(PointerEvents::BoxNone)
                            .child(
                                view()
                                    .w(px(54.0))
                                    .h(px(34.0))
                                    .rounded(px(999.0))
                                    .bg(move || {
                                        if left_active.get() {
                                            rgba(0x2563ebdd)
                                        } else {
                                            rgba(0x0f172ac0)
                                        }
                                    })
                                    .border_1()
                                    .border_color(rgba(0xffffff44))
                                    .shadow_md()
                                    .items_center()
                                    .justify_center()
                                    .on_touch(move |ev: &TouchEvent| match ev.phase {
                                        TouchPhase::Start => {
                                            left_active.set(true);
                                            hl.send_control(ControlMsg::MouseButton {
                                                button: ProtoMouseButton::Left,
                                                down: true,
                                            });
                                        }
                                        TouchPhase::End | TouchPhase::Cancel => {
                                            if left_active.get_untracked() {
                                                left_active.set(false);
                                                hl.send_control(ControlMsg::MouseButton {
                                                    button: ProtoMouseButton::Left,
                                                    down: false,
                                                });
                                            }
                                        }
                                        TouchPhase::Move => {}
                                    })
                                    .child(
                                        text("L")
                                            .text_size(px(12.5))
                                            .font_weight(WEIGHT_HEADING)
                                            .text_color(rgb(0xf8fafc)),
                                    ),
                            )
                            .child(
                                view()
                                    .w(px(54.0))
                                    .h(px(34.0))
                                    .rounded(px(999.0))
                                    .bg(move || {
                                        if right_active.get() {
                                            rgba(0x2563ebdd)
                                        } else {
                                            rgba(0x0f172ac0)
                                        }
                                    })
                                    .border_1()
                                    .border_color(rgba(0xffffff44))
                                    .shadow_md()
                                    .items_center()
                                    .justify_center()
                                    .on_touch(move |ev: &TouchEvent| match ev.phase {
                                        TouchPhase::Start => {
                                            right_active.set(true);
                                            hr.send_control(ControlMsg::MouseButton {
                                                button: ProtoMouseButton::Right,
                                                down: true,
                                            });
                                        }
                                        TouchPhase::End | TouchPhase::Cancel => {
                                            if right_active.get_untracked() {
                                                right_active.set(false);
                                                hr.send_control(ControlMsg::MouseButton {
                                                    button: ProtoMouseButton::Right,
                                                    down: false,
                                                });
                                            }
                                        }
                                        TouchPhase::Move => {}
                                    })
                                    .child(
                                        text("R")
                                            .text_size(px(12.5))
                                            .font_weight(WEIGHT_HEADING)
                                            .text_color(rgb(0xf8fafc)),
                                    ),
                            ),
                    )
            },
        ))
}

// ---------------------------------------------------------------------------
// 6. Mouse Mode Gesture Help & Virtual Mouse Sheet (matches img02.jpg bottom)
// ---------------------------------------------------------------------------

pub fn mobile_gesture_help_sheet(st: AppState, tab: SessionTab) -> impl IntoElement {
    let tr = st.tr();
    let show_vm = tab.mobile_show_virtual_mouse.get();
    let show_lr = tab.mobile_show_lr_buttons.get();
    let zoom = tab.zoom.get();
    let t_vm = tab.clone();
    let t_lr = tab.clone();
    let t_reset = tab.clone();
    let t_close = tab.clone();

    let checkbox_row = |checked: bool, label: &'static str, on_tap: Box<dyn Fn()>| {
        view()
            .flex_row()
            .items_center()
            .gap_2()
            .py(px(4.0))
            .on_press(move |_: &PressEvent| on_tap())
            .child(
                view()
                    .size(px(20.0))
                    .rounded(px(5.0))
                    .bg(if checked {
                        rgb(0x2563eb)
                    } else {
                        rgba(0x00000000)
                    })
                    .border_1()
                    .border_color(if checked {
                        rgb(0x2563eb)
                    } else {
                        rgb(0x94a3b8)
                    })
                    .items_center()
                    .justify_center()
                    .children(checked.then(|| icon_view(Icon::Check, 13.0, "#ffffff"))),
            )
            .child(
                text(label)
                    .text_size(px(13.0))
                    .font_weight(WEIGHT_REGULAR)
                    .text_color(rgb(0xf8fafc)),
            )
    };

    let gesture_card = |hint: &'static str, act: &'static str| {
        view()
            .flex_1()
            .p(px(8.0))
            .rounded(px(10.0))
            .bg(rgba(0xffffff0d))
            .border_1()
            .border_color(rgba(0xffffff14))
            .items_center()
            .gap(px(2.0))
            .child(
                text(hint)
                    .text_size(px(11.0))
                    .text_color(rgb(0x94a3b8)),
            )
            .child(
                text(act)
                    .text_size(px(12.5))
                    .font_weight(WEIGHT_HEADING)
                    .text_color(rgb(0xf8fafc)),
            )
    };

    view()
        .w_full()
        .px(px(14.0))
        .pt(px(12.0))
        .pb(px(12.0))
        .rounded(px(16.0))
        .bg(rgba(0x0f172af2))
        .border_1()
        .border_color(rgba(0xffffff26))
        .shadow_xl()
        .gap_2()
        // Header: Mouse Mode badge + Reset Zoom + close
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px(px(12.0))
                        .h(px(32.0))
                        .rounded(px(999.0))
                        .bg(rgb(0x2563eb))
                        .child(icon_view(Icon::Mouse, 15.0, "#ffffff"))
                        .child(
                            text(tr.mobile_mouse_mode())
                                .text_size(px(13.0))
                                .font_weight(WEIGHT_HEADING)
                                .text_color(rgb(0xffffff)),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .children((zoom > 1.02).then(|| {
                            action_btn(
                                format!("{} ({:.1}x)", tr.mobile_reset_zoom(), zoom),
                                rgb(0x334155),
                                rgb(0xf8fafc),
                                None,
                                move || {
                                    t_reset.zoom.set(1.0);
                                    t_reset.pan_x.set(0.0);
                                    t_reset.pan_y.set(0.0);
                                    t_reset.sync_video_transform();
                                },
                            )
                        }))
                        .child(
                            view()
                                .size(px(30.0))
                                .rounded(px(8.0))
                                .bg(rgba(0xffffff14))
                                .items_center()
                                .justify_center()
                                .on_press(move |_: &PressEvent| {
                                    t_close.mobile_gesture_help.set(false);
                                })
                                .child(icon_view(Icon::Close, 15.0, "#e2e8f0")),
                        ),
                ),
        )
        // Compact toggle row: right scroll wheel & optional bottom L/R buttons
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_4()
                .child(checkbox_row(
                    show_vm,
                    tr.mobile_show_virtual_mouse(),
                    Box::new(move || t_vm.mobile_show_virtual_mouse.update(|v| *v = !*v)),
                ))
                .child(checkbox_row(
                    show_lr,
                    tr.mobile_show_lr_buttons(),
                    Box::new(move || t_lr.mobile_show_lr_buttons.update(|v| *v = !*v)),
                )),
        )
        // 2x3 Mouse Mode gesture legend
        .child(
            view()
                .gap(px(6.0))
                .child(
                    view()
                        .flex_row()
                        .gap(px(6.0))
                        .child(gesture_card(
                            tr.mobile_gesture_tap_hint(),
                            tr.mobile_gesture_tap_act(),
                        ))
                        .child(gesture_card(
                            tr.mobile_gesture_long_hint(),
                            tr.mobile_gesture_long_act(),
                        ))
                        .child(gesture_card(
                            tr.mobile_gesture_drag_hint(),
                            tr.mobile_gesture_drag_act(),
                        )),
                )
                .child(
                    view()
                        .flex_row()
                        .gap(px(6.0))
                        .child(gesture_card(
                            tr.mobile_gesture_wheel_hint(),
                            tr.mobile_gesture_wheel_act(),
                        ))
                        .child(gesture_card(
                            tr.mobile_gesture_pan_hint(),
                            tr.mobile_gesture_pan_act(),
                        ))
                        .child(gesture_card(
                            tr.mobile_gesture_zoom_hint(),
                            tr.mobile_gesture_zoom_act(),
                        )),
                ),
        )
}

// ---------------------------------------------------------------------------
// 7. Mobile More Menu Sheet (`⋮`)
// ---------------------------------------------------------------------------

pub fn mobile_more_sheet(st: AppState, tab: SessionTab, pal: Palette) -> impl IntoElement {
    let tr = st.tr();
    let title = tab.title.get();
    let rtt = tab.rtt_ms.get();
    let fps = tab.fps.get();
    let preset = tab.quality_preset.get();
    let (rw, rh) = tab.remote_size.get();

    let st_back = st.clone();
    let st_disc = st.clone();
    let disc_id = tab.id;
    let t_info = tab.clone();
    let t_res = tab.clone();
    let t_qual = tab.clone();
    let t_tun = tab.clone();
    let t_idr = tab.clone();
    let t_cad = tab.clone();
    let t_zoom = tab.clone();
    let t_close = tab.clone();

    view()
        .w_full()
        .px(px(14.0))
        .py(px(12.0))
        .rounded(px(16.0))
        .bg(pal.surface)
        .border_1()
        .border_color(pal.border)
        .shadow_xl()
        .gap_2()
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    text(format!("{title} · {rtt}ms · {:.0}fps ({rw}×{rh})", fps))
                        .text_size(px(12.5))
                        .font_weight(WEIGHT_HEADING)
                        .text_color(pal.fg),
                )
                .child(
                    view()
                        .size(px(28.0))
                        .rounded(px(6.0))
                        .items_center()
                        .justify_center()
                        .on_press(move |_: &PressEvent| t_close.mobile_more_menu.set(false))
                        .child(icon_view(Icon::Close, 15.0, pal.muted_hex)),
                ),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .gap_2()
                .child(action_btn(
                    tr.mobile_back_devices(),
                    pal.surface_alt,
                    pal.fg,
                    Some(pal.border),
                    move || {
                        st_back.active_tab.set(None);
                    },
                ))
                .child(action_btn(
                    tr.resolution_title(),
                    pal.surface_alt,
                    pal.fg,
                    Some(pal.border),
                    move || {
                        t_res.mobile_more_menu.set(false);
                        t_res.show_res_menu.update(|v| *v = !*v);
                    },
                ))
                .child(action_btn(
                    tr.quality_short(preset),
                    pal.surface_alt,
                    pal.fg,
                    Some(pal.border),
                    move || {
                        let next = preset.next();
                        t_qual.quality_preset.set(next);
                        t_qual.handle.set_quality_preset(next);
                    },
                ))
                .child(action_btn(
                    tr.conn_info_title(),
                    pal.surface_alt,
                    pal.fg,
                    Some(pal.border),
                    move || {
                        t_info.mobile_more_menu.set(false);
                        t_info.show_conn_info.update(|v| *v = !*v);
                    },
                ))
                .child(action_btn(
                    tr.viewer_tunnels(),
                    pal.surface_alt,
                    pal.fg,
                    Some(pal.border),
                    move || {
                        t_tun.mobile_more_menu.set(false);
                        t_tun.show_tunnels.update(|v| *v = !*v);
                    },
                ))
                .child(action_btn(
                    tr.viewer_keyframe(),
                    pal.surface_alt,
                    pal.fg,
                    Some(pal.border),
                    move || {
                        t_idr.handle.request_keyframe();
                        t_idr.mobile_more_menu.set(false);
                    },
                ))
                .child(action_btn(
                    tr.mobile_reset_zoom(),
                    pal.surface_alt,
                    pal.fg,
                    Some(pal.border),
                    move || {
                        t_zoom.zoom.set(1.0);
                        t_zoom.pan_x.set(0.0);
                        t_zoom.pan_y.set(0.0);
                        t_zoom.sync_video_transform();
                        t_zoom.mobile_more_menu.set(false);
                    },
                ))
                .child(action_btn(
                    "Ctrl+Alt+Del",
                    pal.surface_alt,
                    pal.warning,
                    Some(pal.border),
                    move || {
                        t_cad.handle.send_control(ControlMsg::SendCtrlAltDel);
                        t_cad.mobile_more_menu.set(false);
                    },
                ))
                .child(action_btn(
                    tr.viewer_disconnect(),
                    pal.danger_bg,
                    pal.danger,
                    None,
                    move || st_disc.close_session(disc_id),
                )),
        )
}

// ---------------------------------------------------------------------------
// 8. RelayDesk Floating Dark-Glass Pill Dock & Collapse Button
// ---------------------------------------------------------------------------

/// Centered RelayDesk-style floating dark-glass pill dock with 6 high-frequency controls:
/// `⌨️` (Input Active toggle) | `🖱️` (Mouse Mode & wheel/L-R sheet) | `>_` (Terminal) |
/// `📁` (Files) | `⋮` (More: Status/Res/Quality/Tunnels/Back/Disconnect) | `⌄` (Collapse)
pub fn mobile_bottom_bar(_st: AppState, tab: SessionTab) -> impl IntoElement {
    let input_active = tab.mobile_input_active.get();
    let gesture_open = tab.mobile_gesture_help.get();
    let term_open = tab.terminal_mode.get() != TerminalMode::Closed;
    let files_open = tab.show_files.get();
    let more_open = tab.mobile_more_menu.get();

    let t_ime = tab.clone();
    let t_mouse = tab.clone();
    let t_term = tab.clone();
    let t_files = tab.clone();
    let t_more = tab.clone();
    let t_coll = tab.clone();

    let dock_icon = |icon: Icon, a11y: &'static str, active: bool, on_tap: Box<dyn Fn()>| {
        view()
            .w(px(44.0))
            .h(px(38.0))
            .rounded(px(999.0))
            .bg(if active {
                rgb(0x2563eb)
            } else {
                rgba(0x00000000)
            })
            .items_center()
            .justify_center()
            .role(AccessibilityRole::Button)
            .label(a11y)
            .on_press(move |_: &PressEvent| on_tap())
            .child(icon_view(icon, 19.0, if active { "#ffffff" } else { "#e2e8f0" }))
    };

    view()
        .w_full()
        .pt(px(6.0))
        .pb_safe_area_plus(px(8.0))
        .items_center()
        .pointer_events(PointerEvents::BoxNone)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(999.0))
                .bg(rgba(0x0f172ae6))
                .border_1()
                .border_color(rgba(0xffffff24))
                .shadow_xl()
                .child(dock_icon(
                    Icon::Keyboard,
                    "激活输入",
                    input_active,
                    Box::new(move || {
                        if t_ime.mobile_input_active.get_untracked() {
                            deactivate_mobile_input(&t_ime);
                        } else {
                            activate_mobile_input(&t_ime);
                        }
                    }),
                ))
                .child(dock_icon(
                    Icon::Mouse,
                    "鼠标模式设置",
                    gesture_open,
                    Box::new(move || {
                        let next = !t_mouse.mobile_gesture_help.get_untracked();
                        t_mouse.mobile_gesture_help.set(next);
                        t_mouse.mobile_more_menu.set(false);
                        t_mouse.show_res_menu.set(false);
                        if next && t_mouse.mobile_input_active.get_untracked() {
                            deactivate_mobile_input(&t_mouse);
                        }
                    }),
                ))
                .child(dock_icon(
                    Icon::Terminal,
                    "远程终端",
                    term_open,
                    Box::new(move || {
                        let next = if t_term.terminal_mode.get_untracked() == TerminalMode::Closed {
                            TerminalMode::Full
                        } else {
                            TerminalMode::Closed
                        };
                        if next != TerminalMode::Closed {
                            // Clear remote-desktop IME without calling `dismiss_keyboard()`,
                            // which would race against `terminal_panel`'s `focus_terminal()`.
                            t_term.mobile_input_active.set(false);
                            t_term.mobile_gesture_help.set(false);
                            t_term.mobile_more_menu.set(false);
                        }
                        t_term.set_terminal_mode(next);
                    }),
                ))
                .child(dock_icon(
                    Icon::Folder,
                    "远端文件",
                    files_open,
                    Box::new(move || {
                        let opening = !t_files.show_files.get_untracked();
                        t_files.show_files.set(opening);
                        if opening {
                            deactivate_mobile_input(&t_files);
                            t_files.mobile_gesture_help.set(false);
                            t_files.mobile_more_menu.set(false);
                            if t_files.remote_entries.get_untracked().is_empty() {
                                t_files.files_loading.set(true);
                                t_files
                                    .handle
                                    .list_files(t_files.remote_path.get_untracked());
                            }
                        }
                    }),
                ))
                .child(dock_icon(
                    Icon::MoreVertical,
                    "更多操作",
                    more_open,
                    Box::new(move || {
                        let next = !t_more.mobile_more_menu.get_untracked();
                        t_more.mobile_more_menu.set(next);
                        t_more.mobile_gesture_help.set(false);
                        t_more.show_res_menu.set(false);
                        if next && t_more.mobile_input_active.get_untracked() {
                            deactivate_mobile_input(&t_more);
                        }
                    }),
                ))
                .child(dock_icon(
                    Icon::ChevronDown,
                    "收起工具栏",
                    false,
                    Box::new(move || {
                        t_coll.mobile_toolbar_expanded.set(false);
                        t_coll.mobile_gesture_help.set(false);
                        t_coll.mobile_more_menu.set(false);
                    }),
                )),
        )
}

/// Subtle translucent dark-glass expand pill shown at bottom-right when dock is collapsed.
pub fn mobile_floating_expand_button(tab: SessionTab) -> impl IntoElement {
    let t_exp = tab.clone();
    view()
        .absolute()
        .right(px(12.0))
        .bottom(px(14.0))
        .pb_safe_area()
        .child(
            view()
                .size(px(40.0))
                .rounded(px(999.0))
                .bg(rgba(0x0f172ad8))
                .border_1()
                .border_color(rgba(0xffffff33))
                .shadow_lg()
                .items_center()
                .justify_center()
                .role(AccessibilityRole::Button)
                .label("展开工具栏")
                .on_press(move |_: &PressEvent| {
                    t_exp.mobile_toolbar_expanded.set(true);
                })
                .child(icon_view(Icon::ChevronUp, 19.0, "#f8fafc")),
        )
}

// ---------------------------------------------------------------------------
// 9. Unit Tests for Mouse Mode Gestures & Live IME Engine
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn pt(id: u32, x: f32, y: f32, changed: bool) -> TouchSample {
        TouchSample { id, x, y, changed }
    }

    #[test]
    fn mouse_mode_single_finger_slide_and_tap_left_click() {
        let mut g = MobileMouseGestureState::default();
        let mut out = Vec::new();
        let size = (400.0, 800.0);

        // 1-finger slide moves cursor relatively (never teleports to touch point)
        g.on_touch(TouchPhase::Start, 100.0, &[pt(1, 50.0, 50.0, true)], size, 1.0, &mut out);
        assert!(out.is_empty());
        g.on_touch(TouchPhase::Move, 120.0, &[pt(1, 90.0, 130.0, true)], size, 1.0, &mut out);
        assert!(matches!(out.as_slice(), [MobileGestureAction::MoveCursor { x_norm, y_norm }] if *x_norm > 0.5 && *y_norm > 0.5));
        let moved_pos = g.virtual_cursor;
        out.clear();

        g.on_touch(TouchPhase::End, 150.0, &[pt(1, 90.0, 130.0, true)], size, 1.0, &mut out);
        assert!(out.is_empty(), "slide end must not click");

        // 1-finger tap clicks Left at current virtual cursor (not at (10, 10))
        g.on_touch(TouchPhase::Start, 600.0, &[pt(2, 10.0, 10.0, true)], size, 1.0, &mut out);
        g.on_touch(TouchPhase::End, 660.0, &[pt(2, 11.0, 11.0, true)], size, 1.0, &mut out);
        assert_eq!(
            out,
            vec![
                MobileGestureAction::MoveCursor {
                    x_norm: moved_pos.0,
                    y_norm: moved_pos.1,
                },
                MobileGestureAction::MouseButton {
                    button: ProtoMouseButton::Left,
                    down: true,
                },
                MobileGestureAction::MouseButton {
                    button: ProtoMouseButton::Left,
                    down: false,
                },
            ]
        );
    }

    #[test]
    fn mouse_mode_long_press_right_clicks_without_teleport_or_left_click() {
        let mut g = MobileMouseGestureState::default();
        g.virtual_cursor = (0.3, 0.7);
        let mut out = Vec::new();
        let size = (400.0, 800.0);

        g.on_touch(TouchPhase::Start, 100.0, &[pt(1, 350.0, 50.0, true)], size, 1.0, &mut out);
        g.on_long_press(&mut out);
        assert_eq!(
            out,
            vec![
                MobileGestureAction::MoveCursor {
                    x_norm: 0.3,
                    y_norm: 0.7,
                },
                MobileGestureAction::MouseButton {
                    button: ProtoMouseButton::Right,
                    down: true,
                },
                MobileGestureAction::MouseButton {
                    button: ProtoMouseButton::Right,
                    down: false,
                },
            ]
        );

        // Lifting finger after long press must NOT emit a trailing Left click.
        out.clear();
        g.on_touch(TouchPhase::End, 600.0, &[pt(1, 350.0, 50.0, true)], size, 1.0, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn mouse_mode_double_tap_and_drag_holds_left_button_for_selection() {
        let mut g = MobileMouseGestureState::default();
        let mut out = Vec::new();
        let size = (400.0, 800.0);

        // First quick tap
        g.on_touch(TouchPhase::Start, 100.0, &[pt(1, 200.0, 300.0, true)], size, 1.0, &mut out);
        g.on_touch(TouchPhase::End, 150.0, &[pt(1, 200.0, 300.0, true)], size, 1.0, &mut out);
        out.clear();

        // Second tap within 320ms followed by drag -> Left down + MoveCursor + Left up
        g.on_touch(TouchPhase::Start, 280.0, &[pt(2, 202.0, 301.0, true)], size, 1.0, &mut out);
        g.on_touch(TouchPhase::Move, 310.0, &[pt(2, 240.0, 301.0, true)], size, 1.0, &mut out);
        assert!(matches!(
            out.as_slice(),
            [
                MobileGestureAction::MoveCursor { .. },
                MobileGestureAction::MouseButton {
                    button: ProtoMouseButton::Left,
                    down: true
                },
                MobileGestureAction::MoveCursor { x_norm, .. }
            ] if *x_norm > 0.5
        ));

        out.clear();
        g.on_touch(TouchPhase::End, 400.0, &[pt(2, 240.0, 301.0, true)], size, 1.0, &mut out);
        assert_eq!(
            out,
            vec![MobileGestureAction::MouseButton {
                button: ProtoMouseButton::Left,
                down: false,
            }]
        );
    }

    #[test]
    fn mouse_mode_two_finger_zoom_pan_and_three_finger_wheel() {
        let mut g = MobileMouseGestureState::default();
        let mut out = Vec::new();
        let size = (400.0, 800.0);

        // 2-finger pinch + pan
        g.on_touch(TouchPhase::Start, 100.0, &[pt(1, 100.0, 200.0, true)], size, 1.0, &mut out);
        g.on_touch(
            TouchPhase::Start,
            110.0,
            &[pt(1, 100.0, 200.0, false), pt(2, 200.0, 200.0, true)],
            size,
            1.0,
            &mut out,
        );
        g.on_touch(
            TouchPhase::Move,
            130.0,
            &[pt(1, 80.0, 220.0, true), pt(2, 240.0, 220.0, true)],
            size,
            1.0,
            &mut out,
        );
        assert!(matches!(
            out.as_slice(),
            [MobileGestureAction::ZoomPan { scale_factor, pan_dy, .. }]
            if *scale_factor > 1.1 && *pan_dy > 15.0
        ));
        out.clear();
        // Lift both fingers one by one (Android TouchTracker includes lifted finger with changed=true)
        g.on_touch(
            TouchPhase::End,
            150.0,
            &[pt(1, 80.0, 220.0, false), pt(2, 240.0, 220.0, true)],
            size,
            1.0,
            &mut out,
        );
        g.on_touch(TouchPhase::End, 160.0, &[pt(1, 80.0, 220.0, true)], size, 1.0, &mut out);
        assert!(out.is_empty(), "zoom/pan release must not trigger click");

        // 3-finger vertical drag -> mouse wheel
        g.on_touch(TouchPhase::Start, 500.0, &[pt(3, 100.0, 300.0, true)], size, 1.0, &mut out);
        g.on_touch(
            TouchPhase::Start,
            505.0,
            &[pt(3, 100.0, 300.0, false), pt(4, 180.0, 300.0, true)],
            size,
            1.0,
            &mut out,
        );
        g.on_touch(
            TouchPhase::Start,
            510.0,
            &[
                pt(3, 100.0, 300.0, false),
                pt(4, 180.0, 300.0, false),
                pt(5, 260.0, 300.0, true),
            ],
            size,
            1.0,
            &mut out,
        );
        g.on_touch(
            TouchPhase::Move,
            530.0,
            &[
                pt(3, 100.0, 270.0, true),
                pt(4, 180.0, 270.0, true),
                pt(5, 260.0, 270.0, true),
            ],
            size,
            1.0,
            &mut out,
        );
        assert!(matches!(
            out.as_slice(),
            [MobileGestureAction::MouseWheel { dx, dy }] if *dx == 0.0 && *dy < -50.0
        ));
    }

    #[test]
    fn live_ime_handles_cjk_composition_backspace_and_ctrl_chords() {
        let mut ime = MobileLiveImeState::default();

        // Direct English typing
        let (acts, reset) = ime.on_change("1a", &[]);
        assert_eq!(acts, vec![LiveImeAction::Text("a".into())]);
        assert_eq!(reset, None);

        // Backspace deletes last char
        let (acts, _) = ime.on_change("1", &[]);
        assert_eq!(
            acts,
            vec![LiveImeAction::KeyCombo(vec![UnifiedKeyCode::Backspace])]
        );

        // Backspace on sentinel deletes `"1"` -> sends Backspace AND resets sentinel to `"1"`
        let (acts, reset) = ime.on_change("", &[]);
        assert_eq!(
            acts,
            vec![LiveImeAction::KeyCombo(vec![UnifiedKeyCode::Backspace])]
        );
        assert_eq!(reset, Some("1".into()));

        // Chinese Pinyin composition: buffered while composing, flushed cleanly on commit!
        let (acts, _) = ime.on_composition_change(true, &[]);
        assert!(acts.is_empty());
        let (acts, _) = ime.on_change("1nihao", &[]);
        assert!(acts.is_empty(), "must not send intermediate Pinyin");
        // Android InputBox fires on_change with committed Chinese BEFORE composition ends:
        let (acts, _) = ime.on_change("1你好", &[]);
        assert!(acts.is_empty());
        let (acts, _) = ime.on_composition_change(false, &[]);
        assert_eq!(acts, vec![LiveImeAction::Text("你好".into())]);

        // Active virtual Ctrl modifier + typing 'c' sends Ctrl+C!
        let (acts, _) = ime.on_change("1你好c", &[UnifiedKeyCode::ControlLeft]);
        assert_eq!(
            acts,
            vec![LiveImeAction::KeyCombo(vec![
                UnifiedKeyCode::ControlLeft,
                UnifiedKeyCode::KeyC,
            ])]
        );
    }
}
