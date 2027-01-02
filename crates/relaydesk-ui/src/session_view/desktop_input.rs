use super::files_drawer::handle_file_drop;
use crate::keymap::map_key_event_for_platform;
use crate::mobile_controls::{MobileTouchUiState, apply_mobile_gesture_actions};
use crate::state::{AppState, SessionTab, TerminalMode};
#[cfg(target_os = "windows")]
use crate::video_renderer::{NATIVE_VIDEO_COMPONENT_NAME, VideoFrameHub};
#[cfg(not(target_os = "windows"))]
use crate::video_renderer::RemoteVideoRenderer;
use crate::video_renderer::{ScaleMode, VideoViewportRect};
use nsh_core::{TouchEvent, element::desktop::current_window, prelude::*};
#[cfg(not(target_os = "windows"))]
use nsh_gpu::GpuViewExt;
use relaydesk_proto::{ControlMsg, MouseButton as ProtoMouseButton, UnifiedKeyCode};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
#[cfg(not(target_os = "windows"))]
use std::sync::Arc;

/// Tracks desktop mouse button and keyboard down/up state across NSH input events so:
/// - All mouse buttons (Left, Right, Middle, Back, Forward) support clicks AND hold-and-drag:
///   - Left: `on_press_down` -> `on_mouse_move` -> `on_mouse_up(Left)`
///   - Right: `on_context_menu` (press-down on Windows & Linux) -> `on_mouse_move` -> `on_mouse_up(Right)`
///   - Middle/Back/Forward: first `on_mouse_move` with `pressed_button` emits `down: true`;
///     stationary click emits `down: true` + `down: false` on `on_mouse_up`.
/// - Held mouse buttons and keys are released cleanly on canvas blur, window focus loss,
///   in-window root mouse-up, off-window release reconciliation, or unmount (tab switch / close /
///   Full terminal), preventing stuck inputs remotely.
#[derive(Default)]
struct DesktopInputState {
    held_mask: u8,
    held_keys: Vec<UnifiedKeyCode>,
    /// Buttons that were already pressed when the pointer entered `video_surface` externally
    /// (e.g. from the toolbar/popover/outside the window) so we never synthesize phantom holds/clicks.
    ignored_external_mask: u8,
    /// Set on `on_mouse_leave` so if a backend delivers `on_move` without `on_mouse_enter`,
    /// an already-pressed foreign button is still ignored.
    left_canvas: bool,
}

impl DesktopInputState {
    const ALL_BUTTONS: [ProtoMouseButton; 5] = [
        ProtoMouseButton::Left,
        ProtoMouseButton::Right,
        ProtoMouseButton::Middle,
        ProtoMouseButton::Back,
        ProtoMouseButton::Forward,
    ];

    const fn bit(btn: ProtoMouseButton) -> u8 {
        match btn {
            ProtoMouseButton::Left => 1 << 0,
            ProtoMouseButton::Right => 1 << 1,
            ProtoMouseButton::Middle => 1 << 2,
            ProtoMouseButton::Back => 1 << 3,
            ProtoMouseButton::Forward => 1 << 4,
        }
    }

    const fn to_proto(btn: MouseButton) -> ProtoMouseButton {
        match btn {
            MouseButton::Left => ProtoMouseButton::Left,
            MouseButton::Right => ProtoMouseButton::Right,
            MouseButton::Middle => ProtoMouseButton::Middle,
            MouseButton::Back => ProtoMouseButton::Back,
            MouseButton::Forward => ProtoMouseButton::Forward,
        }
    }

    const fn is_down(&self, btn: ProtoMouseButton) -> bool {
        (self.held_mask & Self::bit(btn)) != 0
    }

    fn set_down(&mut self, btn: ProtoMouseButton, down: bool) {
        if down {
            self.held_mask |= Self::bit(btn);
        } else {
            self.held_mask &= !Self::bit(btn);
        }
    }

    fn on_press_down(&mut self, nx: f32, ny: f32, out: &mut Vec<ControlMsg>) {
        out.push(ControlMsg::MouseMove { x_norm: nx, y_norm: ny });
        if !self.is_down(ProtoMouseButton::Left) {
            self.set_down(ProtoMouseButton::Left, true);
            out.push(ControlMsg::MouseButton {
                button: ProtoMouseButton::Left,
                down: true,
            });
        }
    }

    /// On Windows (`WM_RBUTTONDOWN`) and Linux GTK (`BUTTON_SECONDARY` press), `on_context_menu`
    /// fires immediately on right-button press-down; keeping `Right` held until `on_mouse_up`
    /// enables both instant right-click and right-button hold-and-drag.
    fn on_right_down(&mut self, nx: f32, ny: f32, out: &mut Vec<ControlMsg>) {
        self.ignored_external_mask &= !Self::bit(ProtoMouseButton::Right);
        out.push(ControlMsg::MouseMove { x_norm: nx, y_norm: ny });
        if !self.is_down(ProtoMouseButton::Right) {
            self.set_down(ProtoMouseButton::Right, true);
            out.push(ControlMsg::MouseButton {
                button: ProtoMouseButton::Right,
                down: true,
            });
        }
    }

    fn on_mouse_enter(&mut self, pressed: Option<MouseButton>) {
        self.left_canvas = false;
        if let Some(btn) = pressed.map(Self::to_proto)
            && !self.is_down(btn) {
                self.ignored_external_mask |= Self::bit(btn);
            }
    }

    fn on_mouse_leave(&mut self) {
        self.left_canvas = true;
    }

    fn reconcile_pressed_buttons(
        &mut self,
        pressed: Option<ProtoMouseButton>,
        out: &mut Vec<ControlMsg>,
    ) {
        match pressed {
            None => {
                // No button is physically held anymore (e.g. released outside the window).
                for btn in Self::ALL_BUTTONS {
                    if self.is_down(btn) {
                        self.set_down(btn, false);
                        out.push(ControlMsg::MouseButton {
                            button: btn,
                            down: false,
                        });
                    }
                }
                self.ignored_external_mask = 0;
            }
            Some(p) => {
                // NSH reports the lowest-numbered held button, so any lower bit still marked down
                // must have been released outside the canvas.
                let p_bit = Self::bit(p);
                for btn in Self::ALL_BUTTONS {
                    let b = Self::bit(btn);
                    if b < p_bit {
                        if self.is_down(btn) {
                            self.set_down(btn, false);
                            out.push(ControlMsg::MouseButton {
                                button: btn,
                                down: false,
                            });
                        }
                        self.ignored_external_mask &= !b;
                    }
                }
            }
        }
    }

    fn on_move(
        &mut self,
        nx: f32,
        ny: f32,
        pressed: Option<MouseButton>,
        out: &mut Vec<ControlMsg>,
    ) {
        let proto = pressed.map(Self::to_proto);
        if self.left_canvas {
            self.left_canvas = false;
            if let Some(btn) = proto
                && !self.is_down(btn) {
                    self.ignored_external_mask |= Self::bit(btn);
                }
        }
        self.reconcile_pressed_buttons(proto, out);
        out.push(ControlMsg::MouseMove { x_norm: nx, y_norm: ny });
        if let Some(btn) = proto {
            let bit = Self::bit(btn);
            // Middle/Back/Forward start dragging on the first in-canvas move pixel while held down;
            // skip buttons that entered externally already pressed.
            if !matches!(btn, ProtoMouseButton::Left | ProtoMouseButton::Right)
                && !self.is_down(btn)
                && (self.ignored_external_mask & bit) == 0
            {
                self.set_down(btn, true);
                out.push(ControlMsg::MouseButton {
                    button: btn,
                    down: true,
                });
            }
        }
    }

    fn on_up(&mut self, nx: f32, ny: f32, button: Option<MouseButton>, out: &mut Vec<ControlMsg>) {
        let Some(btn) = button.map(Self::to_proto) else {
            return;
        };
        let bit = Self::bit(btn);
        let was_ignored = (self.ignored_external_mask & bit) != 0;
        self.ignored_external_mask &= !bit;
        out.push(ControlMsg::MouseMove { x_norm: nx, y_norm: ny });
        if self.is_down(btn) {
            self.set_down(btn, false);
            out.push(ControlMsg::MouseButton {
                button: btn,
                down: false,
            });
        } else if !was_ignored && !matches!(btn, ProtoMouseButton::Left | ProtoMouseButton::Right) {
            // Stationary in-canvas Middle / Back / Forward click (released without moving 1px).
            // Right clicks always arrive via `on_context_menu`; never synthesize phantom Right clicks.
            out.push(ControlMsg::MouseButton {
                button: btn,
                down: true,
            });
            out.push(ControlMsg::MouseButton {
                button: btn,
                down: false,
            });
        }
    }

    /// Release a button that was released elsewhere inside the window (toolbars/popovers/drawers).
    fn on_external_mouse_up(&mut self, button: MouseButton, out: &mut Vec<ControlMsg>) {
        let btn = Self::to_proto(button);
        self.ignored_external_mask &= !Self::bit(btn);
        if self.is_down(btn) {
            self.set_down(btn, false);
            out.push(ControlMsg::MouseButton {
                button: btn,
                down: false,
            });
        }
    }

    fn on_key_down(&mut self, code: UnifiedKeyCode, out: &mut Vec<ControlMsg>) {
        if !self.held_keys.contains(&code) {
            self.held_keys.push(code);
        }
        out.push(ControlMsg::KeyEvent { code, down: true });
    }

    fn on_key_up(&mut self, code: UnifiedKeyCode, out: &mut Vec<ControlMsg>) {
        // Filter stray/unpaired key-ups (e.g., keys pressed before focus or swallowed externally).
        if let Some(pos) = self.held_keys.iter().position(|k| *k == code) {
            self.held_keys.remove(pos);
            out.push(ControlMsg::KeyEvent { code, down: false });
        }
    }

    /// Idempotently release every held mouse button and keyboard key (keys in LIFO order so
    /// non-modifiers release before modifiers).
    fn release_all(&mut self, out: &mut Vec<ControlMsg>) {
        for btn in Self::ALL_BUTTONS {
            if self.is_down(btn) {
                self.set_down(btn, false);
                out.push(ControlMsg::MouseButton {
                    button: btn,
                    down: false,
                });
            }
        }
        for code in self.held_keys.drain(..).rev() {
            out.push(ControlMsg::KeyEvent { code, down: false });
        }
    }
}

fn release_all_held_inputs(tab: &SessionTab, input_state: &Rc<RefCell<DesktopInputState>>) {
    let mut msgs = Vec::new();
    input_state.borrow_mut().release_all(&mut msgs);
    for msg in msgs {
        tab.handle.send_control(msg);
    }
}

pub(super) fn video_surface(
    st: AppState,
    tab: SessionTab,
    mobile: bool,
    mobile_touch: Option<MobileTouchUiState>,
) -> impl IntoElement {
    let hub = tab.video_hub.clone();
    let canvas_ref = element_ref();
    let input_state = Rc::new(RefCell::new(DesktopInputState::default()));

    // Auto-focus desktop canvas when active & uncovered, blur + release held inputs whenever
    // covered by overlays/drawers/popovers/Settings/Full terminal/disconnect or deactivated,
    // and refocus cleanly after closing Split terminal or the last blocking overlay.
    if !mobile {
        let focus_ref = canvas_ref;
        let t_hook = tab.clone();
        let is_hook = Rc::clone(&input_state);
        *tab.desktop_mouse_up_hook.borrow_mut() = Some(Rc::new(move |btn: MouseButton| {
            let mut msgs = Vec::with_capacity(1);
            is_hook.borrow_mut().on_external_mouse_up(btn, &mut msgs);
            for msg in msgs {
                t_hook.handle.send_control(msg);
            }
        }));

        let schedule_focus_if_eligible = {
            let st_f = st.clone();
            let t_f = tab.clone();
            move || {
                let st_c = st_f.clone();
                let t_c = t_f.clone();
                let fref = focus_ref;
                st_f.app_owner.run(|| {
                    spawn(async move {
                        next_frame().await;
                        if st_c.active_tab.get_untracked() == Some(t_c.id)
                            && t_c.is_desktop_canvas_focus_eligible_untracked(
                                st_c.settings_open.get_untracked(),
                            )
                        {
                            fref.focus();
                        }
                    });
                });
            }
        };

        let initially_active = st.active_tab.get_untracked() == Some(tab.id);
        let initially_blocked =
            tab.has_desktop_blocking_overlay_untracked(st.settings_open.get_untracked());
        let initially_focus_eligible = initially_active
            && tab.is_desktop_canvas_focus_eligible_untracked(st.settings_open.get_untracked());
        if initially_focus_eligible {
            schedule_focus_if_eligible();
        }

        let was_active = Rc::new(Cell::new(initially_active));
        let was_blocked = Rc::new(Cell::new(initially_blocked));
        let was_term_open = Rc::new(Cell::new(
            tab.term.terminal_mode.get_untracked() != TerminalMode::Closed,
        ));
        let st_vis = st.clone();
        let t_vis = tab.clone();
        let is_vis = Rc::clone(&input_state);
        effect(move || {
            let settings_open = st_vis.settings_open.get();
            let is_active = st_vis.active_tab.get() == Some(t_vis.id);
            let blocked = t_vis.has_desktop_blocking_overlay(settings_open);
            let term_open = t_vis.term.terminal_mode.get() != TerminalMode::Closed;

            let prev_active = was_active.replace(is_active);
            let prev_blocked = was_blocked.replace(blocked);
            let prev_term_open = was_term_open.replace(term_open);

            match compute_desktop_canvas_vis_action(
                prev_active,
                prev_blocked,
                prev_term_open,
                is_active,
                blocked,
                term_open,
            ) {
                DesktopCanvasVisAction::ReleaseAndBlur => {
                    release_all_held_inputs(&t_vis, &is_vis);
                    focus_ref.blur();
                }
                DesktopCanvasVisAction::ScheduleFocus => {
                    schedule_focus_if_eligible();
                }
                DesktopCanvasVisAction::None => {}
            }
        });

        let st_wfocus = st.clone();
        let t_wfocus = tab.clone();
        let is_wfocus = Rc::clone(&input_state);
        current_window().on_focus_change(move |focused| {
            if !focused && st_wfocus.active_tab.get_untracked() == Some(t_wfocus.id) {
                release_all_held_inputs(&t_wfocus, &is_wfocus);
            }
        });

        let t_cleanup = tab.clone();
        let is_cleanup = Rc::clone(&input_state);
        cleanup(move || {
            *t_cleanup.desktop_mouse_up_hook.borrow_mut() = None;
            release_all_held_inputs(&t_cleanup, &is_cleanup);
        });
    }

    let map_point = {
        let t = tab.clone();
        move |px_x: f32, px_y: f32| -> (f32, f32) {
            let (cw, ch) = t.canvas_bounds.get_untracked();
            let (rw, rh) = t.video_hub.remote_dimensions();
            let (mode, zoom, pan_x, pan_y) = t.video_hub.view_transform();
            let vp = VideoViewportRect::compute(crate::video_renderer::ViewportParams {
                canvas_w: cw,
                canvas_h: ch,
                scale: pixel_ratio().max(1.0),
                remote_w: rw,
                remote_h: rh,
                mode,
                zoom,
                pan_x,
                pan_y,
            });
            vp.point_to_norm(px_x, px_y)
        }
    };

    let t_layout = tab.clone();
    let ms_enter = Rc::clone(&input_state);
    let ms_leave = Rc::clone(&input_state);
    let t_mmove = tab.clone();
    let mp_mmove = map_point.clone();
    let ms_mmove = Rc::clone(&input_state);
    let t_pdown = tab.clone();
    let mp_pdown = map_point.clone();
    let ms_pdown = Rc::clone(&input_state);
    let t_mup = tab.clone();
    let mp_mup = map_point.clone();
    let ms_mup = Rc::clone(&input_state);
    let t_ctx = tab.clone();
    let mp_ctx = map_point.clone();
    let ms_ctx = Rc::clone(&input_state);
    let t_wheel = tab.clone();
    let t_kdown = tab.clone();
    let is_kdown = Rc::clone(&input_state);
    let t_kup = tab.clone();
    let is_kup = Rc::clone(&input_state);
    let t_blur = tab.clone();
    let is_blur = Rc::clone(&input_state);
    let st_drop = st.clone();
    let t_drop = tab.clone();
    let t_touch = tab.clone();
    let mt_touch = mobile_touch.clone();
    let t_long = tab.clone();
    let mt_long = mobile_touch;
    let has_cur_sig = tab.has_remote_cursor;

    view()
        .element_ref(&canvas_ref)
        .flex_1()
        .w_full()
        .h_full()
        .relative()
        // Hide the local desktop cursor while a hardware remote cursor bitmap is active so users
        // see a single crisp 0ms-latency remote pointer (I-beam / arrow / resize) with zero double-shadow.
        .cursor(move || {
            if !mobile && has_cur_sig.get() {
                Cursor::None
            } else {
                Cursor::Default
            }
        })
        // Without `.on_text_input` on the desktop canvas, NSH detaches the local IMM32/GTK IME
        // context while keeping physical DOM key codes flowing straight to the remote PC's IME.
        .when(!mobile, |v| v.focusable(true).capture_keys(KeyCapture::All))
        .on_layout(move |b: &Bounds<Points>| {
            let w = b.size.width.0;
            let h = b.size.height.0;
            if w < 1.0 || h < 1.0 {
                return;
            }
            t_layout.canvas_bounds.set((w, h));
            let (rw, rh) = t_layout.video_hub.remote_dimensions();
            let mode = t_layout.scale_mode.get_untracked();
            let zoom = t_layout.zoom.get_untracked();
            let px_cur = t_layout.pan_x.get_untracked();
            let py_cur = t_layout.pan_y.get_untracked();
            let (cx, cy) = VideoViewportRect::clamp_pan(crate::video_renderer::ViewportParams {
                canvas_w: w,
                canvas_h: h,
                scale: pixel_ratio().max(1.0),
                remote_w: rw,
                remote_h: rh,
                mode,
                zoom,
                pan_x: px_cur,
                pan_y: py_cur,
            });
            if (cx - px_cur).abs() > 0.5 || (cy - py_cur).abs() > 0.5 {
                t_layout.pan_x.set(cx);
                t_layout.pan_y.set(cy);
                t_layout.sync_video_transform();
            } else {
                t_layout.video_hub.request_redraw();
            }
        })
        // Desktop pointer events: full per-button down / drag / up for Left, Right, Middle, Back, Forward
        .on_mouse_enter(move |ev: &MouseEvent| {
            if mobile {
                return;
            }
            ms_enter.borrow_mut().on_mouse_enter(ev.pressed_button);
        })
        .on_mouse_leave(move |_: &MouseEvent| {
            if mobile {
                return;
            }
            ms_leave.borrow_mut().on_mouse_leave();
        })
        .on_mouse_move(move |ev: &MouseEvent| {
            if mobile {
                return;
            }
            // In Original 1:1 mode, smoothly edge-pan oversized remote screens (e.g. 2K/4K on 1080p).
            if t_mmove.scale_mode.get_untracked() == ScaleMode::Original1to1 {
                let (cw, ch) = t_mmove.canvas_bounds.get_untracked();
                let (rw, rh) = t_mmove.video_hub.remote_dimensions();
                let (px_pan, py_pan) = compute_desktop_1to1_pan(
                    ev.position.x.0,
                    ev.position.y.0,
                    cw,
                    ch,
                    pixel_ratio().max(1.0),
                    rw,
                    rh,
                );
                if (t_mmove.pan_x.get_untracked() - px_pan).abs() > 0.5
                    || (t_mmove.pan_y.get_untracked() - py_pan).abs() > 0.5
                {
                    t_mmove.pan_x.set(px_pan);
                    t_mmove.pan_y.set(py_pan);
                    t_mmove.sync_video_transform();
                }
            }
            let (nx, ny) = mp_mmove(ev.position.x.0, ev.position.y.0);
            t_mmove
                .last_local_mouse_at
                .set(Some(std::time::Instant::now()));
            t_mmove.video_hub.set_cursor_pos(nx, ny, true);
            let mut msgs = Vec::with_capacity(2);
            ms_mmove
                .borrow_mut()
                .on_move(nx, ny, ev.pressed_button, &mut msgs);
            for msg in msgs {
                t_mmove.handle.send_control(msg);
            }
        })
        .on_press_down(move |ev: &PressEvent| {
            if mobile {
                return;
            }
            canvas_ref.focus();
            let (nx, ny) = mp_pdown(ev.position.x.0, ev.position.y.0);
            t_pdown
                .last_local_mouse_at
                .set(Some(std::time::Instant::now()));
            t_pdown.video_hub.set_cursor_pos(nx, ny, true);
            let mut msgs = Vec::with_capacity(2);
            ms_pdown.borrow_mut().on_press_down(nx, ny, &mut msgs);
            for msg in msgs {
                t_pdown.handle.send_control(msg);
            }
        })
        .on_context_menu(move |ev: &ContextMenuEvent| {
            if mobile || ev.pointer_type.is_none() {
                return;
            }
            canvas_ref.focus();
            let (nx, ny) = mp_ctx(ev.position.x.0, ev.position.y.0);
            t_ctx
                .last_local_mouse_at
                .set(Some(std::time::Instant::now()));
            t_ctx.video_hub.set_cursor_pos(nx, ny, true);
            let mut msgs = Vec::with_capacity(2);
            ms_ctx.borrow_mut().on_right_down(nx, ny, &mut msgs);
            for msg in msgs {
                t_ctx.handle.send_control(msg);
            }
        })
        .on_mouse_up(move |ev: &MouseEvent| {
            if mobile {
                return;
            }
            let (nx, ny) = mp_mup(ev.position.x.0, ev.position.y.0);
            t_mup
                .last_local_mouse_at
                .set(Some(std::time::Instant::now()));
            t_mup.video_hub.set_cursor_pos(nx, ny, true);
            let mut msgs = Vec::with_capacity(3);
            ms_mup.borrow_mut().on_up(nx, ny, ev.button, &mut msgs);
            for msg in msgs {
                t_mup.handle.send_control(msg);
            }
        })
        .on_wheel(move |ev: &WheelEvent| {
            let (dx, dy) = normalize_desktop_wheel_delta(ev.delta, cfg!(target_os = "windows"));
            if dx.abs() > 1e-4 || dy.abs() > 1e-4 {
                t_wheel
                    .handle
                    .send_control(ControlMsg::MouseWheel { dx, dy });
            }
        })
        // Keyboard forwarding:
        // - PC desktop forwards physical DOM codes straight to the remote OS's IME.
        // - Mobile uses client-side Android IME via `mobile_ime_bar` (skips composing key events here).
        .on_key_down(move |ev: &KeyEvent| {
            if let Some(code) = map_key_event_for_platform(ev, mobile) {
                if !mobile {
                    let mut msgs = Vec::with_capacity(1);
                    is_kdown.borrow_mut().on_key_down(code, &mut msgs);
                    for msg in msgs {
                        t_kdown.handle.send_control(msg);
                    }
                } else {
                    t_kdown
                        .handle
                        .send_control(ControlMsg::KeyEvent { code, down: true });
                }
            }
        })
        .on_key_up(move |ev: &KeyEvent| {
            if let Some(code) = map_key_event_for_platform(ev, mobile) {
                if !mobile {
                    let mut msgs = Vec::with_capacity(1);
                    is_kup.borrow_mut().on_key_up(code, &mut msgs);
                    for msg in msgs {
                        t_kup.handle.send_control(msg);
                    }
                } else {
                    t_kup
                        .handle
                        .send_control(ControlMsg::KeyEvent { code, down: false });
                }
            }
        })
        .on_blur(move || {
            if !mobile {
                release_all_held_inputs(&t_blur, &is_blur);
            }
        })
        // Desktop external drag-and-drop file upload onto canvas
        .on_file_drop(move |ev: &FileDropEvent| {
            handle_file_drop(&st_drop, &t_drop, &ev.uris, true);
        })
        // Mobile Mouse Mode: long-press -> right click at current virtual cursor (never teleports)
        .on_long_press(move |_: &PressEvent| {
            if !mobile {
                return;
            }
            let Some(mt) = &mt_long else {
                return;
            };
            let mut actions = Vec::with_capacity(3);
            mt.router.borrow_mut().on_long_press(&mut actions);
            apply_mobile_gesture_actions(&t_long, &actions);
        })
        // Mobile Mouse Mode multi-touch (matches RustDesk Mouse Mode in img02.jpg):
        // - 1-finger slide: relative cursor move
        // - 1-finger tap: left click
        // - 1-finger long press: right click
        // - Double-tap & move: left hold-drag (selection / window drag)
        // - 2-finger move & pinch: pan & zoom canvas (+ 2-finger quick tap: right click)
        // - 3-finger vertical drag: remote mouse wheel
        .on_touch(move |ev: &TouchEvent| {
            if !mobile {
                return;
            }
            if let Some(mt) = &mt_touch {
                mt.dispatch_touch(&t_touch, None, ev);
            }
        })
        // Underlying video presentation surface:
        // - Windows: native Direct2D `NativeComponent` drawing BGRA frames directly onto the
        //   window's D3D11/Direct2D device (works on 100% of Windows GPUs including non-D3D12
        //   cards like Glenfly, avoids headless OpenGL readback, and eliminates ~1s wgpu cold init).
        // - Android / Linux: zero-readback NSH `wgpu` surface.
        .child({
            #[cfg(target_os = "windows")]
            {
                let hub_id = VideoFrameHub::register(&hub);
                native(NATIVE_VIDEO_COMPONENT_NAME)
                    .prop("hub_id", nsh_core::JsonValue::from(hub_id.to_string()))
                    .flex_1()
                    .w_full()
                    .h_full()
            }
            #[cfg(not(target_os = "windows"))]
            {
                gpu_view()
                    .flex_1()
                    .w_full()
                    .h_full()
                    .renderer(move || RemoteVideoRenderer::new(Arc::clone(&hub)))
            }
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DesktopCanvasVisAction {
    None,
    ReleaseAndBlur,
    ScheduleFocus,
}

fn compute_desktop_canvas_vis_action(
    prev_active: bool,
    prev_blocked: bool,
    prev_term_open: bool,
    is_active: bool,
    blocked: bool,
    term_open: bool,
) -> DesktopCanvasVisAction {
    let prev_uncovered = prev_active && !prev_blocked;
    let uncovered = is_active && !blocked;
    // Release & blur whenever leaving the active tab (even if a non-modal drawer already set
    // `blocked = true`, because the user may have clicked back onto the canvas) or transitioning
    // from uncovered to blocked.
    if (prev_active && !is_active) || (prev_uncovered && !uncovered) {
        DesktopCanvasVisAction::ReleaseAndBlur
    } else if (!prev_uncovered && uncovered && !term_open)
        || (is_active && uncovered && prev_term_open && !term_open)
    {
        DesktopCanvasVisAction::ScheduleFocus
    } else {
        DesktopCanvasVisAction::None
    }
}

/// Convert NSH's platform [`WheelDelta`] into RelayDesk's protocol `MouseWheel` logical scroll
/// notches (`+dy` = scroll up, `+dx` = scroll right), avoiding the 120× double-scaling bug
/// where Windows hosts multiply protocol notches by `WHEEL_DELTA (120.0)`.
fn normalize_desktop_wheel_delta(delta: WheelDelta, is_windows_viewer: bool) -> (f32, f32) {
    match delta {
        WheelDelta::Lines(p) => {
            // On Windows NSH, 1 mouse notch multiplies by `SPI_GETWHEELSCROLLLINES` /
            // `SPI_GETWHEELSCROLLCHARS` (default 3.0 lines; NSH does not expose the OS setting to
            // Rust), whereas Linux GTK emits ~1.0 line per click. Normalize both to ~1.0 notch.
            let div = if is_windows_viewer { 3.0 } else { 1.0 };
            (
                (p.x / div).clamp(-10.0, 10.0),
                (-p.y / div).clamp(-10.0, 10.0),
            )
        }
        WheelDelta::Points(p) => (
            (p.x.0 / 40.0).clamp(-10.0, 10.0),
            (-p.y.0 / 40.0).clamp(-10.0, 10.0),
        ),
    }
}

/// Smoothly map a desktop pointer position `(mx, my)` inside `(cw, ch)` to a `(pan_x, pan_y)`
/// offset when viewing an oversized remote desktop in `ScaleMode::Original1to1`.
fn compute_desktop_1to1_pan(
    mx: f32,
    my: f32,
    cw: f32,
    ch: f32,
    scale: f32,
    rw: u32,
    rh: u32,
) -> (f32, f32) {
    let cw = cw.max(1.0);
    let ch = ch.max(1.0);
    let scale = scale.max(0.5);
    let base_w = (rw.max(1) as f32) / scale;
    let base_h = (rh.max(1) as f32) / scale;

    let pan_axis = |pos: f32, view_len: f32, content_len: f32| -> f32 {
        let overflow = content_len - view_len;
        if overflow <= 1.0 {
            return 0.0;
        }
        let max_pan = overflow * 0.5;
        // 8% inner edge margin lets users reach 0% and 100% of the remote screen effortlessly.
        let margin = 0.08_f32;
        let t = ((pos / view_len) - margin) / (1.0 - 2.0 * margin);
        let clamped_t = t.clamp(0.0, 1.0);
        // t=0 (left/top edge) -> +max_pan; t=1 (right/bottom edge) -> -max_pan.
        max_pan * (1.0 - 2.0 * clamped_t)
    };

    (
        pan_axis(mx, cw, base_w),
        pan_axis(my, ch, base_h),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_mouse_supports_right_and_middle_hold_drag_and_stationary_clicks() {
        let mut st = DesktopInputState::default();
        let mut out = Vec::new();

        // 1. Right-button hold & drag: context_menu (down) -> move(Right) -> mouse_up(Right)
        st.on_right_down(0.2, 0.3, &mut out);
        st.on_move(0.4, 0.5, Some(MouseButton::Right), &mut out);
        st.on_up(0.4, 0.5, Some(MouseButton::Right), &mut out);
        assert_eq!(
            out,
            vec![
                ControlMsg::MouseMove { x_norm: 0.2, y_norm: 0.3 },
                ControlMsg::MouseButton { button: ProtoMouseButton::Right, down: true },
                ControlMsg::MouseMove { x_norm: 0.4, y_norm: 0.5 },
                ControlMsg::MouseMove { x_norm: 0.4, y_norm: 0.5 },
                ControlMsg::MouseButton { button: ProtoMouseButton::Right, down: false },
            ]
        );

        // 2. Middle-button hold & drag: move(Middle) starts hold, subsequent moves stream, mouse_up releases.
        out.clear();
        st.on_move(0.1, 0.1, Some(MouseButton::Middle), &mut out);
        st.on_move(0.6, 0.7, Some(MouseButton::Middle), &mut out);
        st.on_up(0.6, 0.7, Some(MouseButton::Middle), &mut out);
        assert_eq!(
            out,
            vec![
                ControlMsg::MouseMove { x_norm: 0.1, y_norm: 0.1 },
                ControlMsg::MouseButton { button: ProtoMouseButton::Middle, down: true },
                ControlMsg::MouseMove { x_norm: 0.6, y_norm: 0.7 },
                ControlMsg::MouseMove { x_norm: 0.6, y_norm: 0.7 },
                ControlMsg::MouseButton { button: ProtoMouseButton::Middle, down: false },
            ]
        );

        // 3. Stationary middle/back click without moving emits clean press + release.
        out.clear();
        st.on_up(0.5, 0.5, Some(MouseButton::Back), &mut out);
        assert_eq!(
            out,
            vec![
                ControlMsg::MouseMove { x_norm: 0.5, y_norm: 0.5 },
                ControlMsg::MouseButton { button: ProtoMouseButton::Back, down: true },
                ControlMsg::MouseButton { button: ProtoMouseButton::Back, down: false },
            ]
        );

        // 4. Stray Left release without prior press_down (e.g., releasing after clicking toolbar)
        //    only updates cursor position and never emits a phantom Left release.
        out.clear();
        st.on_up(0.3, 0.3, Some(MouseButton::Left), &mut out);
        assert_eq!(out, vec![ControlMsg::MouseMove { x_norm: 0.3, y_norm: 0.3 }]);

        // 5. Stray Right release without prior on_right_down never emits a phantom Right click.
        out.clear();
        st.on_up(0.3, 0.3, Some(MouseButton::Right), &mut out);
        assert_eq!(out, vec![ControlMsg::MouseMove { x_norm: 0.3, y_norm: 0.3 }]);
    }

    #[test]
    fn desktop_mouse_releases_off_canvas_and_ignores_external_presses() {
        let mut st = DesktopInputState::default();
        let mut out = Vec::new();

        // Drag Left off canvas and release over toolbar/popover via root mouse-up hook.
        st.on_press_down(0.2, 0.2, &mut out);
        st.on_mouse_leave();
        out.clear();
        st.on_external_mouse_up(MouseButton::Left, &mut out);
        assert_eq!(
            out,
            vec![ControlMsg::MouseButton {
                button: ProtoMouseButton::Left,
                down: false,
            }]
        );

        // Drag Right outside window, release outside, then re-enter with pressed=None.
        st.on_mouse_enter(None);
        st.on_right_down(0.3, 0.3, &mut out);
        st.on_mouse_leave();
        out.clear();
        st.on_mouse_enter(None);
        st.on_move(0.4, 0.4, None, &mut out);
        assert_eq!(
            out,
            vec![
                ControlMsg::MouseButton {
                    button: ProtoMouseButton::Right,
                    down: false,
                },
                ControlMsg::MouseMove {
                    x_norm: 0.4,
                    y_norm: 0.4,
                },
            ]
        );

        // External Middle press dragged into canvas and released never emits phantom hold/click.
        st.on_mouse_leave();
        out.clear();
        st.on_mouse_enter(Some(MouseButton::Middle));
        st.on_move(0.5, 0.5, Some(MouseButton::Middle), &mut out);
        st.on_up(0.5, 0.5, Some(MouseButton::Middle), &mut out);
        assert_eq!(
            out,
            vec![
                ControlMsg::MouseMove {
                    x_norm: 0.5,
                    y_norm: 0.5,
                },
                ControlMsg::MouseMove {
                    x_norm: 0.5,
                    y_norm: 0.5,
                },
            ]
        );

        // Chorded release outside window: if Left dropped while Middle stayed held, reconciling
        // on_move(Some(Middle)) releases Left and starts Middle drag cleanly.
        st.on_mouse_enter(None);
        st.on_press_down(0.1, 0.1, &mut out);
        out.clear();
        st.on_move(0.2, 0.2, Some(MouseButton::Middle), &mut out);
        assert_eq!(
            out,
            vec![
                ControlMsg::MouseButton {
                    button: ProtoMouseButton::Left,
                    down: false,
                },
                ControlMsg::MouseMove {
                    x_norm: 0.2,
                    y_norm: 0.2,
                },
                ControlMsg::MouseButton {
                    button: ProtoMouseButton::Middle,
                    down: true,
                },
            ]
        );
        out.clear();
        st.on_external_mouse_up(MouseButton::Middle, &mut out);
        assert_eq!(
            out,
            vec![ControlMsg::MouseButton {
                button: ProtoMouseButton::Middle,
                down: false,
            }]
        );
    }

    #[test]
    fn desktop_wheel_normalization_matches_protocol_notches() {
        // Windows 1 mouse notch down (+3.0 lines in NSH) -> -1.0 protocol notch (NOT -360.0!)
        let (dx, dy) = normalize_desktop_wheel_delta(WheelDelta::Lines(point(0.0, 3.0)), true);
        assert_eq!(dx, 0.0);
        assert!((dy - (-1.0)).abs() < 0.001);

        // Linux GTK 1 mouse notch up (-1.0 line in NSH) -> +1.0 protocol notch
        let (_, dy_linux) =
            normalize_desktop_wheel_delta(WheelDelta::Lines(point(0.0, -1.0)), false);
        assert!((dy_linux - 1.0).abs() < 0.001);

        // Smooth touchpad Points (40pt down -> -1.0 notch, clamped within ±10)
        let (dx_tp, dy_tp) =
            normalize_desktop_wheel_delta(WheelDelta::Points(point(px(20.0), px(40.0))), true);
        assert!((dx_tp - 0.5).abs() < 0.001);
        assert!((dy_tp - (-1.0)).abs() < 0.001);

        let (_, dy_clamped) =
            normalize_desktop_wheel_delta(WheelDelta::Lines(point(0.0, -999.0)), false);
        assert_eq!(dy_clamped, 10.0);
    }

    #[test]
    fn desktop_input_releases_held_buttons_and_keys_lifo_and_is_idempotent() {
        let mut st = DesktopInputState::default();
        let mut out = Vec::new();

        st.on_press_down(0.2, 0.2, &mut out);
        st.on_right_down(0.2, 0.2, &mut out);
        st.on_key_down(UnifiedKeyCode::ControlLeft, &mut out);
        st.on_key_down(UnifiedKeyCode::KeyA, &mut out);
        // OS auto-repeat of KeyA must not duplicate entry in held_keys.
        st.on_key_down(UnifiedKeyCode::KeyA, &mut out);
        // Released Shift or KeyZ before blur shouldn't produce spurious release.
        out.clear();
        st.on_key_up(UnifiedKeyCode::KeyZ, &mut out);
        assert!(out.is_empty(), "unpaired key-up must emit zero messages");

        out.clear();
        st.release_all(&mut out);
        assert_eq!(
            out,
            vec![
                ControlMsg::MouseButton {
                    button: ProtoMouseButton::Left,
                    down: false,
                },
                ControlMsg::MouseButton {
                    button: ProtoMouseButton::Right,
                    down: false,
                },
                ControlMsg::KeyEvent {
                    code: UnifiedKeyCode::KeyA,
                    down: false,
                },
                ControlMsg::KeyEvent {
                    code: UnifiedKeyCode::ControlLeft,
                    down: false,
                },
            ]
        );

        // Second release_all is strictly idempotent (zero duplicate up events).
        out.clear();
        st.release_all(&mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn desktop_original_1to1_pan_covers_full_remote_desktop_edges() {
        // Remote 1280x720 fits inside 1920x1080 window -> zero pan.
        assert_eq!(
            compute_desktop_1to1_pan(100.0, 100.0, 1920.0, 1080.0, 1.0, 1280, 720),
            (0.0, 0.0)
        );

        // Remote 2560x1440 inside 1280x720 window (overflow = 1280x720, max_pan = 640x360).
        let (px_l, py_t) = compute_desktop_1to1_pan(40.0, 20.0, 1280.0, 720.0, 1.0, 2560, 1440);
        assert!((px_l - 640.0).abs() < 0.01);
        assert!((py_t - 360.0).abs() < 0.01);

        let (px_c, py_c) = compute_desktop_1to1_pan(640.0, 360.0, 1280.0, 720.0, 1.0, 2560, 1440);
        assert!(px_c.abs() < 0.01);
        assert!(py_c.abs() < 0.01);

        let (px_r, py_b) =
            compute_desktop_1to1_pan(1240.0, 700.0, 1280.0, 720.0, 1.0, 2560, 1440);
        assert!((px_r - (-640.0)).abs() < 0.01);
        assert!((py_b - (-360.0)).abs() < 0.01);
    }

    #[test]
    fn desktop_canvas_vis_releases_on_tab_switch_even_when_drawer_remained_open() {
        // Active tab had a non-modal drawer open (`blocked = true`), user clicked back onto canvas,
        // then switched tabs (`is_active: true -> false`): must still release & blur!
        assert_eq!(
            compute_desktop_canvas_vis_action(true, true, false, false, true, false),
            DesktopCanvasVisAction::ReleaseAndBlur
        );
        // Uncovered -> blocked still releases & blurs.
        assert_eq!(
            compute_desktop_canvas_vis_action(true, false, false, true, true, false),
            DesktopCanvasVisAction::ReleaseAndBlur
        );
        // Blocked -> uncovered with terminal closed schedules focus.
        assert_eq!(
            compute_desktop_canvas_vis_action(true, true, false, true, false, false),
            DesktopCanvasVisAction::ScheduleFocus
        );
        // Closing terminal on active uncovered tab schedules focus.
        assert_eq!(
            compute_desktop_canvas_vis_action(true, false, true, true, false, false),
            DesktopCanvasVisAction::ScheduleFocus
        );
        // Staying inactive with blocked drawer stays None.
        assert_eq!(
            compute_desktop_canvas_vis_action(false, true, false, false, true, false),
            DesktopCanvasVisAction::None
        );
    }
}
