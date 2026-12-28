//! Pure Rust Mouse Mode multi-touch gesture recognizer and geometry helpers.

use nsh_core::TouchPhase;
use relaydesk_proto::MouseButton as ProtoMouseButton;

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
    /// Pinch-zoom around canvas-local `(focal_x, focal_y)` and/or two-finger pan the viewport.
    ZoomPan {
        scale_factor: f32,
        focal_x: f32,
        focal_y: f32,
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
                    let prev_dist = self.last_two_dist.max(12.0);
                    let cur_dist = dist.max(12.0);
                    let scale_factor = (cur_dist / prev_dist).clamp(0.5, 2.0);

                    if (center.0 - self.two_start_center.0).hypot(center.1 - self.two_start_center.1)
                        > 8.0
                        || (dist - self.two_start_dist).abs() > 10.0
                    {
                        self.two_moved = true;
                    }
                    if self.two_moved {
                        out.push(MobileGestureAction::ZoomPan {
                            scale_factor,
                            focal_x: center.0,
                            focal_y: center.1,
                            pan_dx: dx,
                            pan_dy: dy,
                        });
                        // Advance `last_two_dist` by the actually emitted factor so a fast
                        // pinch that hits the safety clamp carries its remainder smoothly.
                        self.last_two_dist = prev_dist * scale_factor;
                    } else {
                        self.last_two_dist = dist;
                    }
                    self.last_two_center = center;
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
        let mut g = MobileMouseGestureState {
            virtual_cursor: (0.3, 0.7),
            ..Default::default()
        };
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
            [MobileGestureAction::ZoomPan { scale_factor, focal_x, focal_y, pan_dy, .. }]
            if (*scale_factor - 1.6).abs() < 0.01
                && (*focal_x - 160.0).abs() < 0.01
                && (*focal_y - 220.0).abs() < 0.01
                && *pan_dy > 15.0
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
