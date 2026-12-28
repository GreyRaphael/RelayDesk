//! Cross-view multi-touch pointer router and floating virtual-mouse UI state.

use super::gestures::{MobileGestureAction, MobileMouseGestureState, TouchSample};
use crate::state::SessionTab;
use nsh_core::{TouchEvent, TouchPhase, prelude::*};
use relaydesk_proto::{ControlMsg, MouseButton as ProtoMouseButton};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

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

    pub fn is_wheel_grip_pointer(&self, id: u32) -> bool {
        self.widget_owners
            .iter()
            .any(|&(pid, kind)| pid == id && kind == MobileWidgetKind::WheelGrip)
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
            tab.mobile.mobile_wheel_offset_y.update(|y| {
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
        let samples: Vec<TouchSample> = {
            let router = self.router.borrow();
            ev.points
                .iter()
                .map(|p| {
                    // Use surface/page coordinates for the draggable floating WheelGrip so moving
                    // it does not shift its own frame; use canvas-local `location` for video canvas
                    // pointers so focal-point pinch-zoom matches `canvas_bounds` even when a top
                    // shortcut/notice bar offsets the video canvas vertically.
                    let is_grip = (matches!(source, Some(MobileWidgetKind::WheelGrip))
                        && p.changed)
                        || router.is_wheel_grip_pointer(p.id);
                    let (x, y) = if is_grip {
                        (p.page.x.0, p.page.y.0)
                    } else {
                        (p.location.x.0, p.location.y.0)
                    };
                    TouchSample {
                        id: p.id,
                        x,
                        y,
                        changed: p.changed,
                    }
                })
                .collect()
        };
        let (cw, ch) = tab.canvas_bounds.get_untracked();
        let (rw, rh) = tab.video_hub.remote_dimensions();
        let (mode, zoom, pan_x, pan_y) = tab.video_hub.view_transform();
        let vp = crate::video_renderer::VideoViewportRect::compute(
            crate::video_renderer::ViewportParams {
                canvas_w: cw,
                canvas_h: ch,
                scale: pixel_ratio().max(1.0),
                remote_w: rw,
                remote_h: rh,
                mode,
                zoom,
                pan_x,
                pan_y,
            },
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
                focal_x,
                focal_y,
                pan_dx,
                pan_dy,
            } => {
                let (cw, ch) = t.canvas_bounds.get_untracked();
                let (rw, rh) = t.video_hub.remote_dimensions();
                let mode = t.scale_mode.get_untracked();
                let (new_zoom, clamped_x, clamped_y) =
                    crate::video_renderer::VideoViewportRect::zoom_pan_around_focal(
                        crate::video_renderer::ViewportParams {
                            canvas_w: cw,
                            canvas_h: ch,
                            scale: pixel_ratio().max(1.0),
                            remote_w: rw,
                            remote_h: rh,
                            mode,
                            zoom: t.zoom.get_untracked(),
                            pan_x: t.pan_x.get_untracked(),
                            pan_y: t.pan_y.get_untracked(),
                        },
                        scale_factor,
                        focal_x,
                        focal_y,
                        pan_dx,
                        pan_dy,
                    );
                t.zoom.set(new_zoom);
                t.pan_x.set(clamped_x);
                t.pan_y.set(clamped_y);
                t.sync_video_transform();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;


    fn pt(id: u32, x: f32, y: f32, changed: bool) -> TouchSample {
        TouchSample { id, x, y, changed }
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

}
