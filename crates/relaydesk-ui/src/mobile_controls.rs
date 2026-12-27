//! Android RustDesk-style Mouse Mode gesture engine, 2-state live IME controller
//! (Input Active vs Input Inactive), floating virtual mouse wheel/buttons,
//! top shortcut key bar, bottom action bar, and Mouse Mode gesture guide.

use crate::icons::{Icon, icon_view};
use crate::state::{AppState, SessionTab, TerminalMode};
use crate::theme::{Palette, WEIGHT_HEADING, WEIGHT_REGULAR, action_btn};
use nsh_core::{
    KeyboardDismissMode, KeyboardTaps, TouchEvent, TouchPhase, element::Selection, prelude::*,
};
use relaydesk_proto::{ControlMsg, MouseButton as ProtoMouseButton, UnifiedKeyCode};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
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
const CURSOR_MICRO_DEADZONE: f32 = 0.35;
const DOUBLE_TAP_MAX_MS: f64 = 320.0;
const DOUBLE_TAP_MAX_DIST: f32 = 30.0;
const LONG_PRESS_MIN_MS: f64 = 420.0;
const TWO_FINGER_TAP_MAX_MS: f64 = 340.0;
const THREE_FINGER_SCROLL_STEP: f32 = 12.0;

/// Pure RustDesk-style Android **Mouse Mode** gesture recognizer:
/// - 1-finger slide -> smooth isotropic relative cursor move mapped to the actual rendered
///   remote viewport `(viewport_w, viewport_h)` with primary pointer-ID locking (zero cross-finger
///   jumps, zero X/Y aspect distortion, automatic precision scaling on pinch-zoom)
/// - 1-finger tap -> left click at current virtual cursor
/// - 1-finger long press -> right click at current virtual cursor
/// - Double-tap & drag -> left button hold-drag (text selection / window drag)
/// - Quick double-tap (no drag) -> left double-click
/// - 2-finger pinch & move -> zoom canvas & pan canvas
/// - 2-finger quick tap -> right click at current virtual cursor
/// - 3-finger vertical drag -> remote mouse wheel scroll
pub struct MobileMouseGestureState {
    pub virtual_cursor: (f32, f32),
    primary_pointer_id: Option<u32>,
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
    two_tap_disqualified: bool,

    last_three_y: f32,
    three_scroll_accum: f32,
}

impl Default for MobileMouseGestureState {
    fn default() -> Self {
        Self {
            virtual_cursor: (0.5, 0.5),
            primary_pointer_id: None,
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
            two_tap_disqualified: false,
            last_three_y: 0.0,
            three_scroll_accum: 0.0,
        }
    }
}

impl MobileMouseGestureState {
    /// Process a touch event.
    /// `viewport_size` is the rendered remote desktop rectangle `(vp.w, vp.h)` in points
    /// (which already reflects zoom & aspect ratio so X and Y track identically 1:1).
    pub fn on_touch(
        &mut self,
        phase: TouchPhase,
        timestamp_ms: f64,
        points: &[TouchSample],
        viewport_size: (f32, f32),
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
                    let pt = points[0];
                    let p = (pt.x, pt.y);
                    self.primary_pointer_id = Some(pt.id);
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
                    self.two_tap_disqualified = self.two_tap_disqualified
                        || self.two_moved
                        || self.moved
                        || self.hold_drag_active
                        || self.long_press_fired
                        || self.max_fingers > 2;
                    self.primary_pointer_id = None;
                    self.release_hold_drag_if_active(out);
                    self.last_single_tap = None;
                    let (center, dist) = two_finger_metrics(points[0], points[1]);
                    self.two_down_ts = timestamp_ms;
                    self.two_start_center = center;
                    self.two_start_dist = dist;
                    self.last_two_center = center;
                    self.last_two_dist = dist;
                } else if count >= 3 {
                    self.primary_pointer_id = None;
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
                        // Protocol `MouseWheel` uses logical scroll notches (~1.0 = 120 Win32 units).
                        let wheel = (self.three_scroll_accum / 18.0).clamp(-4.0, 4.0);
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
                    // Lock strictly to `primary_pointer_id` so pointer array reordering or an
                    // unexpected finger swap can never cause a cursor jump.
                    let pt = if let Some(pid) = self.primary_pointer_id {
                        match points.iter().find(|s| s.id == pid) {
                            Some(found) => *found,
                            None => {
                                let fallback = points[0];
                                self.primary_pointer_id = Some(fallback.id);
                                self.last_pos = (fallback.x, fallback.y);
                                return;
                            }
                        }
                    } else {
                        let first = points[0];
                        self.primary_pointer_id = Some(first.id);
                        self.last_pos = (first.x, first.y);
                        return;
                    };

                    let p = (pt.x, pt.y);
                    let dx = p.0 - self.last_pos.0;
                    let dy = p.1 - self.last_pos.1;
                    let step = dx.hypot(dy);

                    if !self.moved
                        && (p.0 - self.down_pos.0).hypot(p.1 - self.down_pos.1) > TAP_MOVE_SLOP
                    {
                        self.moved = true;
                        // Re-anchor on transition out of tap-slop so the cursor begins moving
                        // smoothly from 0 instead of lurching forward by 7.5dp!
                        self.last_pos = p;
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
                        return;
                    }
                    if self.moved {
                        // Filter sub-pixel capacitive tremor when holding finger steady on a button.
                        if step < CURSOR_MICRO_DEADZONE {
                            return;
                        }
                        // Adaptive precision gain: fine 0.72x when aiming slowly, 1.0x normal,
                        // up to 1.35x on brisk cross-screen swipes. Dividing by rendered viewport
                        // `(vp_w, vp_h)` gives exact 1:1 isotropic X/Y tracking at any zoom.
                        let gain = if step <= 3.0 {
                            0.72 + (step / 3.0) * 0.28
                        } else if step <= 14.0 {
                            1.0 + ((step - 3.0) / 11.0) * 0.25
                        } else {
                            1.35
                        };
                        let (vw, vh) = (viewport_size.0.max(1.0), viewport_size.1.max(1.0));
                        let nx = (self.virtual_cursor.0 + (dx * gain) / vw).clamp(0.0, 1.0);
                        let ny = (self.virtual_cursor.1 + (dy * gain) / vh).clamp(0.0, 1.0);
                        self.virtual_cursor = (nx, ny);
                        out.push(MobileGestureAction::MoveCursor {
                            x_norm: nx,
                            y_norm: ny,
                        });
                        self.last_pos = p;
                    }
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
                        && !self.two_tap_disqualified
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
        self.primary_pointer_id = None;
        self.active_count = 0;
        self.max_fingers = 0;
        self.moved = false;
        self.long_press_fired = false;
        self.pending_double_tap = false;
        self.hold_drag_active = false;
        self.two_moved = false;
        self.two_tap_disqualified = false;
        self.three_scroll_accum = 0.0;
    }
}

/// Identifies a floating mobile virtual-mouse widget whose touches share
/// Android's `TouchTracker` stream with `video_surface`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MobileWidgetKind {
    WheelUp,
    WheelGrip,
    WheelDown,
    LeftBtn,
    RightBtn,
}

/// Side-effects emitted by [`MobileTouchRouter`] so widget and canvas handlers
/// stay pure and unit-testable.
#[derive(Debug, Default, PartialEq)]
pub struct MobileTouchEffects {
    pub gesture_actions: Vec<MobileGestureAction>,
    pub wheel_offset_delta: Option<f32>,
    pub emit_middle_click: bool,
    pub left_down_changed: Option<bool>,
    pub right_down_changed: Option<bool>,
    pub wheel_up_changed: Option<bool>,
    pub wheel_down_changed: Option<bool>,
    pub grip_active_changed: Option<bool>,
}

/// Coordinates multi-touch routing between `video_surface` and sibling floating
/// virtual-mouse buttons (`L`/`R`, `∧`/`≡`/`∨`).
///
/// On Android, `TouchTracker.java` sends every tracked pointer in `TouchEvent.points`
/// and marks all of them `changed = true` on `ACTION_MOVE`, while `nsh-core`
/// (`core/touch.rs`) dispatches `Move` only to the first changed pointer's target.
/// Routing both canvas and floating buttons through this shared state keeps cursor
/// dragging alive while holding `L`/`R` (or wheel buttons) and cleanly releases
/// held state on cancel or unmount.
#[derive(Default)]
pub struct MobileTouchRouter {
    pub gestures: MobileMouseGestureState,
    canvas_pointers: Vec<u32>,
    widget_owners: Vec<(u32, MobileWidgetKind)>,
    grip_start_y: f32,
    grip_last_y: f32,
    grip_dragged: bool,
    up_held: bool,
    down_held: bool,
    left_held: bool,
    right_held: bool,
}

impl MobileTouchRouter {
    pub fn handle_touch(
        &mut self,
        source: Option<MobileWidgetKind>,
        phase: TouchPhase,
        timestamp_ms: f64,
        points: &[TouchSample],
        viewport_size: (f32, f32),
    ) -> MobileTouchEffects {
        let mut fx = MobileTouchEffects::default();
        match phase {
            TouchPhase::Start => {
                let mut changed_ids: Vec<u32> =
                    points.iter().filter(|p| p.changed).map(|p| p.id).collect();
                if changed_ids.is_empty()
                    && let Some(first) = points.first()
                {
                    changed_ids.push(first.id);
                }
                match source {
                    None => {
                        for id in changed_ids {
                            self.widget_owners.retain(|(wid, _)| *wid != id);
                            if !self.canvas_pointers.contains(&id) {
                                self.canvas_pointers.push(id);
                            }
                        }
                        let canvas_samples: Vec<TouchSample> = points
                            .iter()
                            .copied()
                            .filter(|p| self.canvas_pointers.contains(&p.id))
                            .collect();
                        if !canvas_samples.is_empty() {
                            self.gestures.on_touch(
                                TouchPhase::Start,
                                timestamp_ms,
                                &canvas_samples,
                                viewport_size,
                                &mut fx.gesture_actions,
                            );
                        }
                    }
                    Some(kind) => {
                        for id in &changed_ids {
                            self.canvas_pointers.retain(|cid| cid != id);
                            self.widget_owners.retain(|(wid, _)| wid != id);
                            self.widget_owners.push((*id, kind));
                        }
                        let first_y = changed_ids
                            .first()
                            .and_then(|id| points.iter().find(|p| p.id == *id))
                            .or_else(|| points.first())
                            .map(|p| p.y)
                            .unwrap_or(0.0);
                        match kind {
                            MobileWidgetKind::LeftBtn => {
                                if !self.left_held {
                                    self.left_held = true;
                                    fx.left_down_changed = Some(true);
                                }
                            }
                            MobileWidgetKind::RightBtn => {
                                if !self.right_held {
                                    self.right_held = true;
                                    fx.right_down_changed = Some(true);
                                }
                            }
                            MobileWidgetKind::WheelUp => {
                                if !self.up_held {
                                    self.up_held = true;
                                    fx.wheel_up_changed = Some(true);
                                }
                            }
                            MobileWidgetKind::WheelDown => {
                                if !self.down_held {
                                    self.down_held = true;
                                    fx.wheel_down_changed = Some(true);
                                }
                            }
                            MobileWidgetKind::WheelGrip => {
                                let grip_count = self
                                    .widget_owners
                                    .iter()
                                    .filter(|(_, k)| *k == MobileWidgetKind::WheelGrip)
                                    .count();
                                if grip_count == 1 {
                                    self.grip_start_y = first_y;
                                    self.grip_last_y = first_y;
                                    self.grip_dragged = false;
                                    fx.grip_active_changed = Some(true);
                                }
                            }
                        }
                    }
                }
            }
            TouchPhase::Move => {
                if let Some((grip_id, _)) = self
                    .widget_owners
                    .iter()
                    .find(|(_, k)| *k == MobileWidgetKind::WheelGrip)
                    .copied()
                    && let Some(pt) = points.iter().find(|p| p.id == grip_id)
                {
                    let dy = pt.y - self.grip_last_y;
                    if (pt.y - self.grip_start_y).abs() > 8.0 {
                        self.grip_dragged = true;
                    }
                    if self.grip_dragged {
                        fx.wheel_offset_delta = Some(dy);
                    }
                    self.grip_last_y = pt.y;
                }
                let canvas_samples: Vec<TouchSample> = points
                    .iter()
                    .copied()
                    .filter(|p| self.canvas_pointers.contains(&p.id))
                    .collect();
                if !canvas_samples.is_empty() {
                    self.gestures.on_touch(
                        TouchPhase::Move,
                        timestamp_ms,
                        &canvas_samples,
                        viewport_size,
                        &mut fx.gesture_actions,
                    );
                }
            }
            TouchPhase::End => {
                let mut lifted_ids: Vec<u32> =
                    points.iter().filter(|p| p.changed).map(|p| p.id).collect();
                if lifted_ids.is_empty()
                    && let Some(first) = points.first()
                {
                    lifted_ids.push(first.id);
                }
                let canvas_samples: Vec<TouchSample> = points
                    .iter()
                    .copied()
                    .filter(|p| self.canvas_pointers.contains(&p.id))
                    .collect();
                let lifted_canvas = lifted_ids
                    .iter()
                    .any(|id| self.canvas_pointers.contains(id));
                self.canvas_pointers.retain(|id| !lifted_ids.contains(id));
                if lifted_canvas && !canvas_samples.is_empty() {
                    self.gestures.on_touch(
                        TouchPhase::End,
                        timestamp_ms,
                        &canvas_samples,
                        viewport_size,
                        &mut fx.gesture_actions,
                    );
                }
                let mut released_kinds = Vec::new();
                self.widget_owners.retain(|(id, kind)| {
                    if lifted_ids.contains(id) {
                        if !released_kinds.contains(kind) {
                            released_kinds.push(*kind);
                        }
                        false
                    } else {
                        true
                    }
                });
                for kind in released_kinds {
                    if self.widget_owners.iter().any(|(_, k)| *k == kind) {
                        continue;
                    }
                    match kind {
                        MobileWidgetKind::LeftBtn => {
                            if self.left_held {
                                self.left_held = false;
                                fx.left_down_changed = Some(false);
                            }
                        }
                        MobileWidgetKind::RightBtn => {
                            if self.right_held {
                                self.right_held = false;
                                fx.right_down_changed = Some(false);
                            }
                        }
                        MobileWidgetKind::WheelUp => {
                            if self.up_held {
                                self.up_held = false;
                                fx.wheel_up_changed = Some(false);
                            }
                        }
                        MobileWidgetKind::WheelDown => {
                            if self.down_held {
                                self.down_held = false;
                                fx.wheel_down_changed = Some(false);
                            }
                        }
                        MobileWidgetKind::WheelGrip => {
                            fx.grip_active_changed = Some(false);
                            if !self.grip_dragged {
                                fx.emit_middle_click = true;
                            }
                            self.grip_dragged = false;
                        }
                    }
                }
            }
            TouchPhase::Cancel => {
                self.canvas_pointers.clear();
                self.widget_owners.clear();
                if self.left_held {
                    self.left_held = false;
                    fx.left_down_changed = Some(false);
                }
                if self.right_held {
                    self.right_held = false;
                    fx.right_down_changed = Some(false);
                }
                if self.up_held {
                    self.up_held = false;
                    fx.wheel_up_changed = Some(false);
                }
                if self.down_held {
                    self.down_held = false;
                    fx.wheel_down_changed = Some(false);
                }
                self.grip_dragged = false;
                fx.grip_active_changed = Some(false);
                self.gestures.on_touch(
                    TouchPhase::Cancel,
                    timestamp_ms,
                    &[],
                    viewport_size,
                    &mut fx.gesture_actions,
                );
            }
        }
        fx
    }

    pub fn release_lr(&mut self) -> MobileTouchEffects {
        let mut fx = MobileTouchEffects::default();
        self.widget_owners
            .retain(|(_, k)| !matches!(k, MobileWidgetKind::LeftBtn | MobileWidgetKind::RightBtn));
        if self.left_held {
            self.left_held = false;
            fx.left_down_changed = Some(false);
        }
        if self.right_held {
            self.right_held = false;
            fx.right_down_changed = Some(false);
        }
        fx
    }

    pub fn release_wheel(&mut self) -> MobileTouchEffects {
        let mut fx = MobileTouchEffects::default();
        self.widget_owners.retain(|(_, k)| {
            !matches!(
                k,
                MobileWidgetKind::WheelUp
                    | MobileWidgetKind::WheelGrip
                    | MobileWidgetKind::WheelDown
            )
        });
        if self.up_held {
            self.up_held = false;
            fx.wheel_up_changed = Some(false);
        }
        if self.down_held {
            self.down_held = false;
            fx.wheel_down_changed = Some(false);
        }
        self.grip_dragged = false;
        fx.grip_active_changed = Some(false);
        fx
    }

    pub fn cancel_all(&mut self) -> MobileTouchEffects {
        self.handle_touch(None, TouchPhase::Cancel, 0.0, &[], (1.0, 1.0))
    }

    pub fn on_long_press(&mut self, out: &mut Vec<MobileGestureAction>) {
        self.gestures.on_long_press(out);
    }
}

/// Shared UI state for the mobile touch router and floating virtual-mouse controls.
#[derive(Clone)]
pub struct MobileTouchUiState {
    pub router: Rc<RefCell<MobileTouchRouter>>,
    pub app_owner: Owner,
    pub up_active: Signal<bool>,
    pub mid_active: Signal<bool>,
    pub down_active: Signal<bool>,
    pub left_active: Signal<bool>,
    pub right_active: Signal<bool>,
    pub scroll_up_gen: Arc<AtomicU64>,
    pub scroll_down_gen: Arc<AtomicU64>,
}

/// Advance a monotonic scroll-loop generation counter and return the new active generation.
fn advance_scroll_gen(gen_ctr: &AtomicU64) -> u64 {
    gen_ctr.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
}

/// True only while the sleeping async scroll loop still owns the latest press generation.
fn scroll_gen_active(gen_ctr: &AtomicU64, my_gen: u64) -> bool {
    gen_ctr.load(Ordering::Acquire) == my_gen
}

impl MobileTouchUiState {
    pub fn new(app_owner: Owner) -> Self {
        app_owner.run(|| Self {
            router: Rc::new(RefCell::new(MobileTouchRouter::default())),
            app_owner,
            up_active: signal(false),
            mid_active: signal(false),
            down_active: signal(false),
            left_active: signal(false),
            right_active: signal(false),
            scroll_up_gen: Arc::new(AtomicU64::new(0)),
            scroll_down_gen: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn apply_effects(&self, tab: &SessionTab, fx: MobileTouchEffects) {
        apply_mobile_gesture_actions(tab, &fx.gesture_actions);
        if let Some(dy) = fx.wheel_offset_delta {
            let (_, ch) = tab.canvas_bounds.get_untracked();
            let limit = ((ch - 150.0) * 0.5).max(20.0);
            tab.mobile_wheel_offset_y.update(|y| {
                *y = (*y + dy).clamp(-limit, limit);
            });
        }
        if let Some(active) = fx.grip_active_changed {
            self.mid_active.set(active);
        }
        if fx.emit_middle_click {
            tab.handle.send_control(ControlMsg::MouseButton {
                button: ProtoMouseButton::Middle,
                down: true,
            });
            tab.handle.send_control(ControlMsg::MouseButton {
                button: ProtoMouseButton::Middle,
                down: false,
            });
        }
        if let Some(down) = fx.left_down_changed {
            self.left_active.set(down);
            tab.handle.send_control(ControlMsg::MouseButton {
                button: ProtoMouseButton::Left,
                down,
            });
        }
        if let Some(down) = fx.right_down_changed {
            self.right_active.set(down);
            tab.handle.send_control(ControlMsg::MouseButton {
                button: ProtoMouseButton::Right,
                down,
            });
        }
        if let Some(active) = fx.wheel_up_changed {
            self.up_active.set(active);
            let my_gen = advance_scroll_gen(&self.scroll_up_gen);
            if active {
                let h = tab.handle.clone();
                let gen_ctr = Arc::clone(&self.scroll_up_gen);
                self.app_owner.run(|| {
                    spawn(async move {
                        while scroll_gen_active(&gen_ctr, my_gen) {
                            h.send_control(ControlMsg::MouseWheel { dx: 0.0, dy: 1.5 });
                            timer(Duration::from_millis(100)).await;
                        }
                    });
                });
            }
        }
        if let Some(active) = fx.wheel_down_changed {
            self.down_active.set(active);
            let my_gen = advance_scroll_gen(&self.scroll_down_gen);
            if active {
                let h = tab.handle.clone();
                let gen_ctr = Arc::clone(&self.scroll_down_gen);
                self.app_owner.run(|| {
                    spawn(async move {
                        while scroll_gen_active(&gen_ctr, my_gen) {
                            h.send_control(ControlMsg::MouseWheel { dx: 0.0, dy: -1.5 });
                            timer(Duration::from_millis(100)).await;
                        }
                    });
                });
            }
        }
    }

    pub fn release_lr(&self, tab: &SessionTab) {
        let fx = self.router.borrow_mut().release_lr();
        self.apply_effects(tab, fx);
    }

    pub fn release_wheel(&self, tab: &SessionTab) {
        let fx = self.router.borrow_mut().release_wheel();
        self.apply_effects(tab, fx);
    }

    pub fn cancel_all(&self, tab: &SessionTab) {
        let fx = self.router.borrow_mut().cancel_all();
        self.apply_effects(tab, fx);
    }

    pub fn dispatch_touch(
        &self,
        tab: &SessionTab,
        source: Option<MobileWidgetKind>,
        ev: &TouchEvent,
    ) {
        let samples: Vec<TouchSample> = ev
            .points
            .iter()
            .map(|p| TouchSample {
                id: p.id,
                x: p.page.x.0,
                y: p.page.y.0,
                changed: p.changed,
            })
            .collect();
        let (cw, ch) = tab.canvas_bounds.get_untracked();
        let (rw, rh) = tab.video_hub.remote_dimensions();
        let (mode, zoom, pan_x, pan_y) = tab.video_hub.view_transform();
        let vp = crate::video_renderer::VideoViewportRect::compute(
            cw,
            ch,
            pixel_ratio().max(1.0),
            rw,
            rh,
            mode,
            zoom,
            pan_x,
            pan_y,
        );
        let fx = self
            .router
            .borrow_mut()
            .handle_touch(source, ev.phase, ev.timestamp, &samples, (vp.w, vp.h));
        self.apply_effects(tab, fx);
    }
}

pub fn apply_mobile_gesture_actions(t: &SessionTab, actions: &[MobileGestureAction]) {
    for &act in actions {
        match act {
            MobileGestureAction::MoveCursor { x_norm, y_norm } => {
                t.video_hub.set_cursor_pos(x_norm, y_norm, true);
                t.handle
                    .send_control(ControlMsg::MouseMove { x_norm, y_norm });
            }
            MobileGestureAction::MouseButton { button, down } => {
                t.handle
                    .send_control(ControlMsg::MouseButton { button, down });
            }
            MobileGestureAction::MouseWheel { dx, dy } => {
                t.handle.send_control(ControlMsg::MouseWheel { dx, dy });
            }
            MobileGestureAction::ZoomPan {
                scale_factor,
                pan_dx,
                pan_dy,
            } => {
                let new_zoom = (t.zoom.get_untracked() * scale_factor).clamp(1.0, 5.0);
                let (cw, ch) = t.canvas_bounds.get_untracked();
                let (rw, rh) = t.video_hub.remote_dimensions();
                let mode = t.scale_mode.get_untracked();
                let (clamped_x, clamped_y) = crate::video_renderer::VideoViewportRect::clamp_pan(
                    cw,
                    ch,
                    pixel_ratio().max(1.0),
                    rw,
                    rh,
                    mode,
                    new_zoom,
                    t.pan_x.get_untracked() + pan_dx,
                    t.pan_y.get_untracked() + pan_dy,
                );
                t.zoom.set(new_zoom);
                t.pan_x.set(clamped_x);
                t.pan_y.set(clamped_y);
                t.sync_video_transform();
            }
        }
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
    /// spurious Backspaces.
    pub fn expire_pending_reset(&mut self, captured_gen: u64) -> bool {
        if !self.pending_reset || self.reset_gen != captured_gen || self.composing {
            return false;
        }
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
    tab.show_conn_info.set(false);
    tab.show_res_menu.set(false);
    tab.mobile_input_active.set(true);
}

/// Clear active mobile input state, virtual modifiers, and Fn row without calling
/// `dismiss_keyboard()` (for keyboard-hide sync or switching directly into the terminal).
pub fn reset_mobile_input_state(tab: &SessionTab) {
    tab.mobile_input_active.set(false);
    tab.mobile_keys_fn.set(false);
    clear_virtual_mods(tab);
}

pub fn deactivate_mobile_input(tab: &SessionTab) {
    reset_mobile_input_state(tab);
    dismiss_keyboard();
}

/// Clear mobile Files drawer and any open inline rename bar cleanly.
pub fn close_files_drawer(tab: &SessionTab) {
    tab.show_files.set(false);
    tab.renaming_path.set(None);
    tab.rename_text.set(String::new());
}

/// Reset transient mobile overlays, input state, and keyboard on disconnect so the
/// Disconnected card & Close button are never covered.
pub fn clear_mobile_overlays_on_disconnect(tab: &SessionTab) {
    deactivate_mobile_input(tab);
    tab.mobile_more_menu.set(false);
    tab.mobile_gesture_help.set(false);
    tab.show_conn_info.set(false);
    tab.show_res_menu.set(false);
    tab.terminal_mode.set(TerminalMode::Closed);
    close_files_drawer(tab);
}

// ---------------------------------------------------------------------------
// 4. Top Shortcut Bar + Live Android IME Strip (RustDesk-style Input Active)
// ---------------------------------------------------------------------------

/// Top dark translucent shortcut bar (Input Active):
/// - Mounts an auto-focused 3-line multiline hidden Android `input()` so Gboard / Chinese IME
///   streams live, Backspace works reliably without pasting, and Android keyboard built-in
///   Left / Right / Up / Down arrow keys work seamlessly via caret tracking.
/// - Every horizontal scroll row uses `KeyboardTaps::Always` + `focusable(false)` pills so
///   tapping `Ctrl`, `Alt`, `Shift`, `Win`, `Fn`, etc. NEVER dismisses the keyboard or exits
///   input mode!
pub fn mobile_shortcut_and_ime_bar(st: AppState, tab: SessionTab) -> impl IntoElement {
    let input_ref = element_ref();
    let ime_engine = Rc::new(RefCell::new(MobileLiveImeState::default()));
    let sel_timer_seq = Rc::new(Cell::new(0u64));
    let input_owner = Owner::current();

    let t_bar = tab.clone();
    let st_bar = st.clone();

    let ime_change = Rc::clone(&ime_engine);
    let t_change = tab.clone();
    let ime_comp = Rc::clone(&ime_engine);
    let t_comp = tab.clone();
    let ime_key = Rc::clone(&ime_engine);
    let t_key = tab.clone();
    let ime_sel = Rc::clone(&ime_engine);
    let seq_sel = Rc::clone(&sel_timer_seq);
    let t_sel = tab.clone();
    let ime_sub = Rc::clone(&ime_engine);
    let t_sub = tab.clone();
    let ime_reset_eff = Rc::clone(&ime_engine);
    let t_eff = tab.clone();

    // Reset sentinel engine whenever Input Active turns on.
    effect(move || {
        if t_eff.mobile_input_active.get() {
            ime_reset_eff.borrow_mut().reset();
            input_ref.focus();
        }
    });

    let apply_actions = move |tab: &SessionTab,
                              ime: &Rc<RefCell<MobileLiveImeState>>,
                              res: LiveImeResult| {
        let mut consumed_mods = false;
        for act in res.actions {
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
        if let Some(reset_text) = res.reset_text {
            let captured_reset_gen = ime.borrow().reset_gen();
            // Select the entire current EditText range (clamped to `edit.length()` in Android's
            // `InputBox.java:1058`) so any keystroke typed before this batch lands is replaced
            // cleanly instead of leaving trailing characters after the sentinel grid.
            input_ref.set_selection(0, i32::MAX as u32);
            input_ref.insert_text(reset_text);
            input_ref.set_selection(IME_CENTER, IME_CENTER);
            let ime_fb = Rc::clone(ime);
            let t_fb = tab.clone();
            input_owner.run(|| {
                set_timeout(Duration::from_millis(800), move || {
                    if !t_fb.mobile_input_active.get_untracked()
                        || t_fb.closing.load(Ordering::Acquire)
                    {
                        return;
                    }
                    ime_fb.borrow_mut().expire_pending_reset(captured_reset_gen);
                });
            });
        }
    };

    view()
        .w_full()
        .relative()
        .pt_safe_area_plus(px(4.0))
        .pb(px(6.0))
        .px(px(6.0))
        .bg(rgba(0x090d16e0))
        .border_b_1()
        .border_color(rgba(0xffffff1a))
        // Live hidden 3-line multiline Android soft-keyboard input (mounted by caller's `when`
        // only in Input Active state, wide enough so the 3 sentinel lines never wrap,
        // click-through & nearly invisible).
        .child({
            let t_c = t_change.clone();
            let ic = Rc::clone(&ime_change);
            let t_cp = t_comp.clone();
            let icp = Rc::clone(&ime_comp);
            let t_k = t_key.clone();
            let ik = Rc::clone(&ime_key);
            let t_sl = t_sel.clone();
            let isl = Rc::clone(&ime_sel);
            let ssl = Rc::clone(&seq_sel);
            let isb = Rc::clone(&ime_sub);
            let t_s = t_sub.clone();
            view()
                .absolute()
                .top(px(0.0))
                .left(px(0.0))
                .w(px(140.0))
                .h(px(72.0))
                .opacity(0.01)
                .overflow_hidden()
                .pointer_events(PointerEvents::None)
                .child(
                    nsh_core::element::input()
                        .element_ref(&input_ref)
                        .w(px(140.0))
                        .h(px(72.0))
                        .multiline(true)
                        .auto_correct(false)
                        .auto_capitalize(AutoCapitalize::None)
                        .value(IME_GRID.to_string())
                        .selected_range((IME_CENTER, IME_CENTER))
                        .auto_focus(true)
                        .submit_behavior(SubmitBehavior::Submit)
                        .on_change(move |txt: &str| {
                            let mods = active_virtual_mods(&t_c);
                            let res = ic.borrow_mut().on_change(txt, &mods);
                            apply_actions(&t_c, &ic, res);
                        })
                        .on_composition_change(move |c: &Composition| {
                            let mods = active_virtual_mods(&t_cp);
                            let res = icp.borrow_mut().on_composition_change(c.composing, &mods);
                            apply_actions(&t_cp, &icp, res);
                        })
                        .on_key_press(move |k: &str| {
                            let mods = active_virtual_mods(&t_k);
                            let acts = ik.borrow_mut().on_key_press(k, &mods);
                            apply_actions(
                                &t_k,
                                &ik,
                                LiveImeResult {
                                    actions: acts,
                                    reset_text: None,
                                },
                            );
                        })
                        .on_selection_change(move |sel: &Selection| {
                            let sel_val = *sel;
                            let captured_gen = isl.borrow().edit_gen();
                            let next_seq = ssl.get().wrapping_add(1);
                            ssl.set(next_seq);
                            let isl_t = Rc::clone(&isl);
                            let ssl_t = Rc::clone(&ssl);
                            let t_t = t_sl.clone();
                            input_owner.run(|| {
                                set_timeout(Duration::from_millis(16), move || {
                                    if ssl_t.get() != next_seq
                                        || !t_t.mobile_input_active.get_untracked()
                                        || t_t.closing.load(Ordering::Acquire)
                                    {
                                        return;
                                    }
                                    let mods = active_virtual_mods(&t_t);
                                    if let Some((act, recenter)) = isl_t
                                        .borrow_mut()
                                        .resolve_selection_arrow(captured_gen, sel_val, &mods)
                                    {
                                        apply_actions(
                                            &t_t,
                                            &isl_t,
                                            LiveImeResult {
                                                actions: vec![act],
                                                reset_text: None,
                                            },
                                        );
                                        input_ref.set_selection(recenter, recenter);
                                    }
                                });
                            });
                        })
                        .on_submit(move |_: &str| {
                            isb.borrow_mut().on_submit();
                            send_with_virtual_mods(&t_s, UnifiedKeyCode::Enter);
                        }),
                )
        })
        // Reactive shortcut keys & status strip
        .child(dynamic(move || {
            let tr = st_bar.tr();
            let input_active = t_bar.mobile_input_active.get();
            let ctrl = t_bar.virtual_ctrl.get();
            let alt = t_bar.virtual_alt.get();
            let shift = t_bar.virtual_shift.get();
            let meta = t_bar.virtual_meta.get();
            let fn_open = t_bar.mobile_keys_fn.get();

            let t_ctrl = t_bar.clone();
            let t_alt = t_bar.clone();
            let t_shift = t_bar.clone();
            let t_meta = t_bar.clone();
            let t_fn = t_bar.clone();
            let t_exit = t_bar.clone();
            let t_clip = t_bar.clone();
            let app_owner = st_bar.app_owner;

            let key_pill = |label: &'static str, active: bool, on_tap: Box<dyn Fn()>| {
                view()
                    .focusable(false)
                    .px(px(10.0))
                    .h(px(32.0))
                    .rounded(px(7.0))
                    .bg(if active { rgb(0x2563eb) } else { rgba(0xffffff16) })
                    .items_center()
                    .justify_center()
                    .active(|s| s.opacity(0.75))
                    .role(AccessibilityRole::Button)
                    .on_press(move |_: &PressEvent| on_tap())
                    .child(
                        text(label)
                            .text_size(px(12.5))
                            .font_weight(WEIGHT_REGULAR)
                            .text_color(rgb(0xf8fafc)),
                    )
            };

            let send_key = |code: UnifiedKeyCode| -> Box<dyn Fn()> {
                let t = t_bar.clone();
                Box::new(move || send_with_virtual_mods(&t, code))
            };

            let send_combo = |keys: Vec<UnifiedKeyCode>| -> Box<dyn Fn()> {
                let t = t_bar.clone();
                Box::new(move || {
                    t.handle.send_key_combo(keys.clone());
                    clear_virtual_mods(&t);
                })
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
                                .focusable(false)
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
                                .child(icon_view(Icon::Keyboard, 13.0, rgb(0x93c5fd)))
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
                                        .focusable(false)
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
                                        .child(icon_view(Icon::Clipboard, 13.0, rgb(0xe2e8f0)))
                                        .child(
                                            text(tr.send_clipboard())
                                                .text_size(px(11.5))
                                                .text_color(rgb(0xe2e8f0)),
                                        ),
                                )
                                .child(
                                    view()
                                        .focusable(false)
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
                // Row 1: exact focused shortcut strip with `KeyboardTaps::Always` so tapping any
                // modifier or shortcut key NEVER dismisses the Android soft keyboard!
                // Ctrl | Alt | Shift | Win | Esc | Tab | Home | End | PageUp | PageDown | Ctrl+A | Ctrl+C | Ctrl+V | Fn
                .child(
                    scroll()
                        .horizontal()
                        .keyboard_taps(KeyboardTaps::Always)
                        .keyboard_dismiss_mode(KeyboardDismissMode::None)
                        .child(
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
                                .child(key_pill("Home", false, send_key(UnifiedKeyCode::Home)))
                                .child(key_pill("End", false, send_key(UnifiedKeyCode::End)))
                                .child(key_pill("PageUp", false, send_key(UnifiedKeyCode::PageUp)))
                                .child(key_pill(
                                    "PageDown",
                                    false,
                                    send_key(UnifiedKeyCode::PageDown),
                                ))
                                .child(key_pill(
                                    "Ctrl+A",
                                    false,
                                    send_combo(vec![
                                        UnifiedKeyCode::ControlLeft,
                                        UnifiedKeyCode::KeyA,
                                    ]),
                                ))
                                .child(key_pill(
                                    "Ctrl+C",
                                    false,
                                    send_combo(vec![
                                        UnifiedKeyCode::ControlLeft,
                                        UnifiedKeyCode::KeyC,
                                    ]),
                                ))
                                .child(key_pill(
                                    "Ctrl+V",
                                    false,
                                    send_combo(vec![
                                        UnifiedKeyCode::ControlLeft,
                                        UnifiedKeyCode::KeyV,
                                    ]),
                                ))
                                .child(key_pill(
                                    "Fn",
                                    fn_open,
                                    Box::new(move || {
                                        t_fn.mobile_keys_fn.update(|v| *v = !*v);
                                    }),
                                )),
                        ),
                )
                // Optional Row 2 (RustDesk-style Fn toggle): F1..F12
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
                    scroll()
                        .horizontal()
                        .keyboard_taps(KeyboardTaps::Always)
                        .keyboard_dismiss_mode(KeyboardDismissMode::None)
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .children(fkeys.into_iter().map(|(lbl, code)| {
                                    key_pill(lbl, false, send_key(code))
                                })),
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
pub fn mobile_floating_virtual_mouse(
    _st: AppState,
    tab: SessionTab,
    touch_ui: MobileTouchUiState,
) -> impl IntoElement {
    let off_sig = tab.mobile_wheel_offset_y;
    let bounds_sig = tab.canvas_bounds;
    let t_wheel_vis = tab.clone();
    let t_wheel_cleanup = tab.clone();
    let ui_wheel_cleanup = touch_ui.clone();
    let ui_wheel_up = touch_ui.clone();
    let ui_wheel_mid = touch_ui.clone();
    let ui_wheel_down = touch_ui.clone();
    let t_wheel_up = tab.clone();
    let t_wheel_mid = tab.clone();
    let t_wheel_down = tab.clone();

    let t_lr_vis = tab.clone();
    let t_lr_cleanup = tab.clone();
    let ui_lr_cleanup = touch_ui.clone();
    let ui_left = touch_ui.clone();
    let ui_right = touch_ui.clone();
    let t_left = tab.clone();
    let t_right = tab.clone();

    let up_active = touch_ui.up_active;
    let mid_active = touch_ui.mid_active;
    let down_active = touch_ui.down_active;
    let left_active = touch_ui.left_active;
    let right_active = touch_ui.right_active;

    view()
        .absolute()
        .inset_0()
        .pointer_events(PointerEvents::BoxNone)
        // Right-edge sleek translucent capsule wheel (`^` / `≡` / `v`), dynamically centered
        // for BOTH portrait and landscape screens (never clipped off-screen!).
        .child(when(
            move || t_wheel_vis.mobile_show_virtual_mouse.get(),
            move || {
                let tc = t_wheel_cleanup.clone();
                let uic = ui_wheel_cleanup.clone();
                // Stop continuous scroll loops and clear wheel pointers whenever the wheel
                // capsule itself unmounts (including toggling it off while L/R stay mounted).
                cleanup(move || {
                    uic.release_wheel(&tc);
                });
                let tu = t_wheel_up.clone();
                let uiu = ui_wheel_up.clone();
                let tm = t_wheel_mid.clone();
                let uim = ui_wheel_mid.clone();
                let td = t_wheel_down.clone();
                let uid = ui_wheel_down.clone();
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
                    .backdrop_blur(px(12.0))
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
                            .on_touch(move |ev: &TouchEvent| {
                                uiu.dispatch_touch(&tu, Some(MobileWidgetKind::WheelUp), ev);
                            })
                            .child(icon_view(Icon::ChevronUp, 20.0, rgb(0xf1f5f9))),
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
                                uim.dispatch_touch(&tm, Some(MobileWidgetKind::WheelGrip), ev);
                            })
                            .child(icon_view(Icon::Grip, 18.0, rgb(0xcbd5e1))),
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
                            .on_touch(move |ev: &TouchEvent| {
                                uid.dispatch_touch(&td, Some(MobileWidgetKind::WheelDown), ev);
                            })
                            .child(icon_view(Icon::ChevronDown, 20.0, rgb(0xf1f5f9))),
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
                let tc = t_lr_cleanup.clone();
                let uic = ui_lr_cleanup.clone();
                // Always release held L/R remote mouse buttons if unmounted mid-hold.
                cleanup(move || {
                    uic.release_lr(&tc);
                });
                let tl = t_left.clone();
                let uil = ui_left.clone();
                let tr = t_right.clone();
                let uir = ui_right.clone();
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
                                    .on_touch(move |ev: &TouchEvent| {
                                        uil.dispatch_touch(&tl, Some(MobileWidgetKind::LeftBtn), ev);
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
                                    .on_touch(move |ev: &TouchEvent| {
                                        uir.dispatch_touch(&tr, Some(MobileWidgetKind::RightBtn), ev);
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
    let pan_x = tab.pan_x.get();
    let pan_y = tab.pan_y.get();
    let can_reset_view = zoom > 1.02 || pan_x.abs() > 1.0 || pan_y.abs() > 1.0;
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
            .role(AccessibilityRole::Checkbox)
            .accessibility_state(AccessibilityState {
                checked: Some(if checked {
                    nsh_core::Checked::True
                } else {
                    nsh_core::Checked::False
                }),
                ..Default::default()
            })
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
                    .children(checked.then(|| icon_view(Icon::Check, 13.0, rgb(0xffffff)))),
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
                        .child(icon_view(Icon::Mouse, 15.0, rgb(0xffffff)))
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
                        .children(can_reset_view.then(|| {
                            let label = if zoom > 1.02 {
                                format!("{} ({:.1}x)", tr.mobile_reset_zoom(), zoom)
                            } else {
                                tr.mobile_reset_zoom().to_string()
                            };
                            action_btn(
                                label,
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
                                .child(icon_view(Icon::Close, 15.0, rgb(0xe2e8f0))),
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
    let t_back = tab.clone();
    let st_disc = st.clone();
    let disc_id = tab.id;
    let t_info = tab.clone();
    let t_res = tab.clone();
    let t_qual = tab.clone();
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
                        .child(icon_view(Icon::Close, 15.0, pal.muted)),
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
                        t_back.mobile_more_menu.set(false);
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
                        t_res.show_conn_info.set(false);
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
                        t_info.show_res_menu.set(false);
                        t_info.show_conn_info.update(|v| *v = !*v);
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
/// `📁` (Files) | `⋮` (More: Status/Res/Quality/Back/Disconnect) | `⌄` (Collapse)
pub fn mobile_bottom_bar(st: AppState, tab: SessionTab) -> impl IntoElement {
    let tr = st.tr();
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
            .child(icon_view(
                icon,
                19.0,
                if active {
                    rgb(0xffffff)
                } else {
                    rgb(0xe2e8f0)
                },
            ))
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
                .bg(rgba(0x0f172ad8))
                .backdrop_blur(px(14.0))
                .border_1()
                .border_color(rgba(0xffffff24))
                .shadow_xl()
                .child(dock_icon(
                    Icon::Keyboard,
                    tr.mobile_dock_activate_input(),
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
                    tr.mobile_dock_mouse_mode(),
                    gesture_open,
                    Box::new(move || {
                        let next = !t_mouse.mobile_gesture_help.get_untracked();
                        t_mouse.mobile_gesture_help.set(next);
                        t_mouse.mobile_more_menu.set(false);
                        t_mouse.show_conn_info.set(false);
                        t_mouse.show_res_menu.set(false);
                        if next && t_mouse.mobile_input_active.get_untracked() {
                            deactivate_mobile_input(&t_mouse);
                        }
                    }),
                ))
                .child(dock_icon(
                    Icon::Terminal,
                    tr.mobile_dock_terminal(),
                    term_open,
                    Box::new(move || {
                        let next = if t_term.terminal_mode.get_untracked() == TerminalMode::Closed {
                            TerminalMode::Full
                        } else {
                            TerminalMode::Closed
                        };
                        if next != TerminalMode::Closed {
                            // Clear remote-desktop IME, modifiers, and Fn row without calling
                            // `dismiss_keyboard()`, which would race against `focus_terminal()`.
                            reset_mobile_input_state(&t_term);
                            t_term.mobile_gesture_help.set(false);
                            t_term.mobile_more_menu.set(false);
                            t_term.show_conn_info.set(false);
                            t_term.show_res_menu.set(false);
                        }
                        t_term.set_terminal_mode(next);
                    }),
                ))
                .child(dock_icon(
                    Icon::Folder,
                    tr.mobile_dock_files(),
                    files_open,
                    Box::new(move || {
                        let opening = !t_files.show_files.get_untracked();
                        if opening {
                            t_files.show_files.set(true);
                            deactivate_mobile_input(&t_files);
                            t_files.mobile_gesture_help.set(false);
                            t_files.mobile_more_menu.set(false);
                            t_files.show_conn_info.set(false);
                            t_files.show_res_menu.set(false);
                            if t_files.remote_entries.get_untracked().is_empty() {
                                t_files.files_loading.set(true);
                                t_files
                                    .handle
                                    .list_files(t_files.remote_path.get_untracked());
                            }
                        } else {
                            close_files_drawer(&t_files);
                        }
                    }),
                ))
                .child(dock_icon(
                    Icon::MoreVertical,
                    tr.mobile_dock_more(),
                    more_open,
                    Box::new(move || {
                        let next = !t_more.mobile_more_menu.get_untracked();
                        t_more.mobile_more_menu.set(next);
                        t_more.mobile_gesture_help.set(false);
                        t_more.show_conn_info.set(false);
                        t_more.show_res_menu.set(false);
                        if next && t_more.mobile_input_active.get_untracked() {
                            deactivate_mobile_input(&t_more);
                        }
                    }),
                ))
                .child(dock_icon(
                    Icon::ChevronDown,
                    tr.mobile_dock_collapse(),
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
pub fn mobile_floating_expand_button(st: AppState, tab: SessionTab) -> impl IntoElement {
    let t_exp = tab.clone();
    let lang = st.language;
    view()
        .absolute()
        .right(px(12.0))
        .bottom(px(14.0))
        .pb_safe_area()
        .child(
            view()
                .size(px(40.0))
                .rounded(px(999.0))
                .bg(rgba(0x0f172ad0))
                .backdrop_blur(px(12.0))
                .border_1()
                .border_color(rgba(0xffffff33))
                .shadow_lg()
                .items_center()
                .justify_center()
                .role(AccessibilityRole::Button)
                .label(move || crate::i18n::Tr(lang.get()).mobile_dock_expand())
                .on_press(move |_: &PressEvent| {
                    t_exp.mobile_toolbar_expanded.set(true);
                })
                .child(icon_view(Icon::ChevronUp, 19.0, rgb(0xf8fafc))),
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
        let viewport = (400.0, 225.0);

        // 1-finger slide moves cursor smoothly & isotropically (never teleports or lurches on slop exit)
        g.on_touch(TouchPhase::Start, 100.0, &[pt(1, 50.0, 50.0, true)], viewport, &mut out);
        assert!(out.is_empty());
        // First move exits tap-slop and re-anchors without a sudden jump
        g.on_touch(TouchPhase::Move, 110.0, &[pt(1, 60.0, 50.0, true)], viewport, &mut out);
        assert!(out.is_empty());
        // Subsequent move slides smoothly in both axes
        g.on_touch(TouchPhase::Move, 120.0, &[pt(1, 100.0, 90.0, true)], viewport, &mut out);
        assert!(matches!(out.as_slice(), [MobileGestureAction::MoveCursor { x_norm, y_norm }] if *x_norm > 0.5 && *y_norm > 0.5));
        // Verify isotropic motion: equal dp delta along X and Y produces equal visual pixel displacement
        // (so dy/vh is scaled properly relative to dx/vw for a 16:9 viewport!)
        let (x1, y1) = g.virtual_cursor;
        let dx_screen = (x1 - 0.5) * viewport.0;
        let dy_screen = (y1 - 0.5) * viewport.1;
        assert!((dx_screen - dy_screen).abs() < 0.01, "X and Y must move isotropically on screen");
        let moved_pos = g.virtual_cursor;
        out.clear();

        // Unexpected pointer ID swap mid-drag must re-anchor instead of jumping!
        g.on_touch(TouchPhase::Move, 130.0, &[pt(99, 300.0, 10.0, true)], viewport, &mut out);
        assert!(out.is_empty());
        assert_eq!(g.virtual_cursor, moved_pos);

        g.on_touch(TouchPhase::End, 150.0, &[pt(99, 300.0, 10.0, true)], viewport, &mut out);
        assert!(out.is_empty(), "slide end must not click");

        // 1-finger tap clicks Left at current virtual cursor (not at (10, 10))
        g.on_touch(TouchPhase::Start, 600.0, &[pt(2, 10.0, 10.0, true)], viewport, &mut out);
        g.on_touch(TouchPhase::End, 660.0, &[pt(2, 11.0, 11.0, true)], viewport, &mut out);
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
        let viewport = (400.0, 225.0);

        g.on_touch(TouchPhase::Start, 100.0, &[pt(1, 350.0, 50.0, true)], viewport, &mut out);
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
        g.on_touch(TouchPhase::End, 600.0, &[pt(1, 350.0, 50.0, true)], viewport, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn mouse_mode_double_tap_and_drag_holds_left_button_for_selection() {
        let mut g = MobileMouseGestureState::default();
        let mut out = Vec::new();
        let viewport = (400.0, 225.0);

        // First quick tap
        g.on_touch(TouchPhase::Start, 100.0, &[pt(1, 200.0, 300.0, true)], viewport, &mut out);
        g.on_touch(TouchPhase::End, 150.0, &[pt(1, 200.0, 300.0, true)], viewport, &mut out);
        out.clear();

        // Second tap within 320ms followed by drag -> Left down on slop exit, then MoveCursor, then Left up
        g.on_touch(TouchPhase::Start, 280.0, &[pt(2, 202.0, 301.0, true)], viewport, &mut out);
        g.on_touch(TouchPhase::Move, 300.0, &[pt(2, 215.0, 301.0, true)], viewport, &mut out);
        assert_eq!(
            out,
            vec![
                MobileGestureAction::MoveCursor { x_norm: 0.5, y_norm: 0.5 },
                MobileGestureAction::MouseButton {
                    button: ProtoMouseButton::Left,
                    down: true,
                },
            ]
        );
        out.clear();
        g.on_touch(TouchPhase::Move, 315.0, &[pt(2, 255.0, 301.0, true)], viewport, &mut out);
        assert!(matches!(
            out.as_slice(),
            [MobileGestureAction::MoveCursor { x_norm, .. }] if *x_norm > 0.5
        ));

        out.clear();
        g.on_touch(TouchPhase::End, 400.0, &[pt(2, 255.0, 301.0, true)], viewport, &mut out);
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
        let viewport = (400.0, 225.0);

        // 2-finger pinch + pan
        g.on_touch(TouchPhase::Start, 100.0, &[pt(1, 100.0, 200.0, true)], viewport, &mut out);
        g.on_touch(
            TouchPhase::Start,
            110.0,
            &[pt(1, 100.0, 200.0, false), pt(2, 200.0, 200.0, true)],
            viewport,
            &mut out,
        );
        g.on_touch(
            TouchPhase::Move,
            130.0,
            &[pt(1, 80.0, 220.0, true), pt(2, 240.0, 220.0, true)],
            viewport,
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
            viewport,
            &mut out,
        );
        g.on_touch(TouchPhase::End, 160.0, &[pt(1, 80.0, 220.0, true)], viewport, &mut out);
        assert!(out.is_empty(), "zoom/pan release must not trigger click");

        // 3-finger vertical drag -> mouse wheel
        g.on_touch(TouchPhase::Start, 500.0, &[pt(3, 100.0, 300.0, true)], viewport, &mut out);
        g.on_touch(
            TouchPhase::Start,
            505.0,
            &[pt(3, 100.0, 300.0, false), pt(4, 180.0, 300.0, true)],
            viewport,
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
            viewport,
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
            viewport,
            &mut out,
        );
        assert!(matches!(
            out.as_slice(),
            [MobileGestureAction::MouseWheel { dx, dy }] if *dx == 0.0 && *dy <= -1.0 && *dy >= -4.0
        ));
    }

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
    fn scroll_wheel_gen_prevents_overlapping_loops() {
        let gen_ctr = AtomicU64::new(0);

        // t=0ms press #1 starts loop #1.
        let g1 = advance_scroll_gen(&gen_ctr);
        assert!(scroll_gen_active(&gen_ctr, g1));

        // t=40ms release invalidates loop #1.
        let g_rel = advance_scroll_gen(&gen_ctr);
        assert!(!scroll_gen_active(&gen_ctr, g1));
        assert!(g_rel > g1);

        // t=70ms press #2 starts loop #2; when loop #1 wakes at t=100ms it MUST exit.
        let g2 = advance_scroll_gen(&gen_ctr);
        assert!(!scroll_gen_active(&gen_ctr, g1));
        assert!(scroll_gen_active(&gen_ctr, g2));

        // Release / unmount cleanup invalidates loop #2.
        let g_stop = advance_scroll_gen(&gen_ctr);
        assert!(!scroll_gen_active(&gen_ctr, g2));
        assert!(g_stop > g2);
    }

    #[test]
    fn palm_touch_during_one_finger_drag_never_emits_right_click() {
        let mut g = MobileMouseGestureState::default();
        let mut out = Vec::new();
        let viewport = (400.0, 225.0);

        // Start 1-finger slide past tap slop (`moved = true`).
        g.on_touch(TouchPhase::Start, 100.0, &[pt(1, 50.0, 50.0, true)], viewport, &mut out);
        g.on_touch(TouchPhase::Move, 120.0, &[pt(1, 80.0, 50.0, true)], viewport, &mut out);
        out.clear();

        // Accidental 2nd finger brushes down and both lift quickly without moving the 2nd finger.
        g.on_touch(
            TouchPhase::Start,
            150.0,
            &[pt(1, 80.0, 50.0, false), pt(2, 300.0, 180.0, true)],
            viewport,
            &mut out,
        );
        g.on_touch(
            TouchPhase::End,
            180.0,
            &[pt(1, 80.0, 50.0, true), pt(2, 300.0, 180.0, false)],
            viewport,
            &mut out,
        );
        g.on_touch(TouchPhase::End, 190.0, &[pt(2, 300.0, 180.0, true)], viewport, &mut out);
        assert!(
            out.is_empty(),
            "palm brush during 1-finger slide must not emit Right click; got {out:?}"
        );

        // Genuine quick 2-finger tap (no prior 1-finger drag) still Right clicks.
        g.on_touch(TouchPhase::Start, 600.0, &[pt(3, 100.0, 100.0, true)], viewport, &mut out);
        g.on_touch(
            TouchPhase::Start,
            615.0,
            &[pt(3, 100.0, 100.0, false), pt(4, 180.0, 100.0, true)],
            viewport,
            &mut out,
        );
        g.on_touch(
            TouchPhase::End,
            670.0,
            &[pt(3, 100.0, 100.0, true), pt(4, 180.0, 100.0, false)],
            viewport,
            &mut out,
        );
        g.on_touch(TouchPhase::End, 680.0, &[pt(4, 180.0, 100.0, true)], viewport, &mut out);
        assert!(
            out.contains(&MobileGestureAction::MouseButton {
                button: ProtoMouseButton::Right,
                down: true,
            }) && out.contains(&MobileGestureAction::MouseButton {
                button: ProtoMouseButton::Right,
                down: false,
            }),
            "genuine 2-finger quick tap must still Right click; got {out:?}"
        );
    }

    #[test]
    fn touch_router_isolates_lr_hold_drag_and_releases_on_cancel_or_unmount() {
        let mut r = MobileTouchRouter::default();
        let viewport = (400.0, 225.0);

        // 1. Thumb presses L button (t1).
        let fx = r.handle_touch(
            Some(MobileWidgetKind::LeftBtn),
            TouchPhase::Start,
            100.0,
            &[pt(1, 160.0, 700.0, true)],
            viewport,
        );
        assert_eq!(fx.left_down_changed, Some(true));
        assert!(fx.gesture_actions.is_empty());

        // 2. Second finger touches video_surface (t2) while t1 stays down: must stay 1-finger cursor mode!
        let fx = r.handle_touch(
            None,
            TouchPhase::Start,
            120.0,
            &[pt(1, 160.0, 700.0, false), pt(2, 100.0, 200.0, true)],
            viewport,
        );
        assert!(fx.gesture_actions.is_empty());

        // 3. Android dispatches Move to LeftBtn (first changed pointer t1) with [t1, t2]:
        //    router must forward t2 to canvas cursor movement without zooming/panning!
        let fx = r.handle_touch(
            Some(MobileWidgetKind::LeftBtn),
            TouchPhase::Move,
            130.0,
            &[pt(1, 160.0, 700.0, true), pt(2, 120.0, 200.0, true)],
            viewport,
        );
        assert!(fx.gesture_actions.is_empty()); // slop exit re-anchor
        let fx = r.handle_touch(
            Some(MobileWidgetKind::LeftBtn),
            TouchPhase::Move,
            140.0,
            &[pt(1, 160.0, 700.0, true), pt(2, 160.0, 200.0, true)],
            viewport,
        );
        assert!(
            matches!(
                fx.gesture_actions.as_slice(),
                [MobileGestureAction::MoveCursor { x_norm, .. }] if *x_norm > 0.5
            ),
            "expected cursor move while L is held, got {:?}",
            fx.gesture_actions
        );

        // 4. Lift t1 (L button) while t2 remains down: releases Left without ending t2 or right-clicking.
        let fx = r.handle_touch(
            Some(MobileWidgetKind::LeftBtn),
            TouchPhase::End,
            160.0,
            &[pt(1, 160.0, 700.0, true), pt(2, 160.0, 200.0, false)],
            viewport,
        );
        assert_eq!(fx.left_down_changed, Some(false));
        assert!(fx.gesture_actions.is_empty());

        // 5. Lift t2 cleanly with zero spurious Right click.
        let fx = r.handle_touch(
            None,
            TouchPhase::End,
            180.0,
            &[pt(2, 160.0, 200.0, true)],
            viewport,
        );
        assert!(fx.gesture_actions.is_empty());

        // 6. Unmounting L/R releases held buttons without touching active wheel loop.
        let _ = r.handle_touch(
            Some(MobileWidgetKind::LeftBtn),
            TouchPhase::Start,
            200.0,
            &[pt(10, 160.0, 700.0, true)],
            viewport,
        );
        let _ = r.handle_touch(
            Some(MobileWidgetKind::WheelUp),
            TouchPhase::Start,
            205.0,
            &[pt(10, 160.0, 700.0, false), pt(11, 380.0, 400.0, true)],
            viewport,
        );
        let fx_wheel = r.release_wheel();
        assert_eq!(fx_wheel.wheel_up_changed, Some(false));
        assert_eq!(fx_wheel.left_down_changed, None);

        let fx_lr = r.release_lr();
        assert_eq!(fx_lr.left_down_changed, Some(false));
        assert_eq!(fx_lr.wheel_up_changed, None);

        // 7. Cancel releases all held widgets and canvas state.
        let _ = r.handle_touch(
            Some(MobileWidgetKind::RightBtn),
            TouchPhase::Start,
            300.0,
            &[pt(20, 220.0, 700.0, true)],
            viewport,
        );
        let fx_cancel = r.handle_touch(None, TouchPhase::Cancel, 310.0, &[], viewport);
        assert_eq!(fx_cancel.right_down_changed, Some(false));
    }

    #[test]
    fn pinch_zoom_one_finger_lift_and_retouch_never_emits_right_click() {
        let mut g = MobileMouseGestureState::default();
        let mut out = Vec::new();
        let viewport = (400.0, 225.0);

        // Start 2-finger pinch and spread far enough to set `two_moved = true`.
        g.on_touch(
            TouchPhase::Start,
            100.0,
            &[pt(1, 100.0, 100.0, true), pt(2, 200.0, 100.0, true)],
            viewport,
            &mut out,
        );
        g.on_touch(
            TouchPhase::Move,
            120.0,
            &[pt(1, 80.0, 100.0, true), pt(2, 260.0, 100.0, true)],
            viewport,
            &mut out,
        );
        assert!(
            out.iter()
                .any(|a| matches!(a, MobileGestureAction::ZoomPan { .. }))
        );
        out.clear();

        // Briefly lift finger 2, place it right back down, then quickly lift both fingers.
        g.on_touch(
            TouchPhase::End,
            140.0,
            &[pt(1, 80.0, 100.0, false), pt(2, 260.0, 100.0, true)],
            viewport,
            &mut out,
        );
        g.on_touch(
            TouchPhase::Start,
            160.0,
            &[pt(1, 80.0, 100.0, false), pt(3, 250.0, 100.0, true)],
            viewport,
            &mut out,
        );
        g.on_touch(
            TouchPhase::End,
            190.0,
            &[pt(1, 80.0, 100.0, true), pt(3, 250.0, 100.0, false)],
            viewport,
            &mut out,
        );
        g.on_touch(
            TouchPhase::End,
            200.0,
            &[pt(3, 250.0, 100.0, true)],
            viewport,
            &mut out,
        );
        assert!(
            !out.iter().any(|a| matches!(
                a,
                MobileGestureAction::MouseButton {
                    button: ProtoMouseButton::Right,
                    ..
                }
            )),
            "pinch lift+retouch must never emit a phantom Right click; got {out:?}"
        );
    }
}
