use crate::icons::{Icon, icon_view};
use crate::keymap::map_key_event_for_platform;
use crate::mobile_controls::{
    MobileTouchUiState, apply_mobile_gesture_actions, close_files_drawer, mobile_bottom_bar,
    mobile_floating_expand_button, mobile_floating_virtual_mouse, mobile_gesture_help_sheet,
    mobile_more_sheet, mobile_shortcut_and_ime_bar, reset_mobile_input_state,
};
use crate::state::{AppState, SessionTab, TerminalMode};
use crate::theme::{
    Palette, WEIGHT_HEADING, WEIGHT_REGULAR, action_btn, icon_btn, is_mobile, styled_input, tip,
    toolbar_btn, toolbar_icon_btn, toolbar_square_icon_btn,
};
use crate::video_renderer::{
    RemoteVideoRenderer, ScaleMode, VideoViewportRect, choose_best_resolution,
};
use nsh_base::{TerminalEvent, alert_dialog};
use nsh_core::{
    KeyboardDismissMode, KeyboardTaps, TouchEvent,
    element::desktop::current_window,
    geometry::Percentage,
    prelude::*,
};
use nsh_gpu::GpuViewExt;
use relaydesk_proto::{
    ControlMsg, FileConflictPolicy, MouseButton as ProtoMouseButton, UnifiedKeyCode,
};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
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
        if let Some(btn) = pressed.map(Self::to_proto) {
            if !self.is_down(btn) {
                self.ignored_external_mask |= Self::bit(btn);
            }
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
            if let Some(btn) = proto {
                if !self.is_down(btn) {
                    self.ignored_external_mask |= Self::bit(btn);
                }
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
        self.held_keys.retain(|k| *k != code);
        out.push(ControlMsg::KeyEvent { code, down: false });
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

/// Complete remote session view (Desktop & Android responsive).
/// Uses fine-grained NSH reactivity so `gpu_view()` (`RemoteVideoRenderer`) and
/// `nsh_base::terminal()` stay mounted across 1s FPS/RTT ticks, toasts, drawers, and popovers.
pub fn session_view(st: AppState, tab: SessionTab) -> impl IntoElement {
    let mobile = is_mobile();
    let dark = st.dark_mode;
    let mobile_touch = mobile.then(|| MobileTouchUiState::new(Owner::current()));

    // Cancel any active mobile gesture / drag / floating-button hold whenever switching away
    // from this keepalive tab, opening Settings, or entering Full terminal mode.
    if let Some(mt) = mobile_touch.clone() {
        let st_mt = st.clone();
        let t_mt = tab.clone();
        let was_interactive = Rc::new(Cell::new(
            st.active_tab.get_untracked() == Some(tab.id)
                && !st.settings_open.get_untracked()
                && tab.terminal_mode.get_untracked() != TerminalMode::Full,
        ));
        effect(move || {
            let interactive = st_mt.active_tab.get() == Some(t_mt.id)
                && !st_mt.settings_open.get()
                && t_mt.terminal_mode.get() != TerminalMode::Full;
            if was_interactive.replace(interactive) && !interactive {
                mt.cancel_all(&t_mt);
            }
        });
    }

    // On mobile, sync Android system soft-keyboard dismissal back to Input-Inactive state:
    // if the user dismisses the keyboard via system Back / hide arrow, exit Input Active cleanly
    // and clear latched virtual modifiers + Fn row.
    if mobile {
        let kb_was_visible = Rc::new(Cell::new(false));
        let t_kb = tab.clone();
        effect(move || {
            let h = keyboard_height().0;
            if h > 20.0 {
                kb_was_visible.set(true);
            } else if kb_was_visible.get() {
                kb_was_visible.set(false);
                if t_kb.mobile_input_active.get_untracked() {
                    reset_mobile_input_state(&t_kb);
                }
            }
        });
    }

    let st_tb = st.clone();
    let t_tb = tab.clone();
    let t_tb_cond = tab.clone();

    let st_sc = st.clone();
    let t_sc = tab.clone();
    let t_sc_cond = tab.clone();

    let st_mtop = st.clone();
    let t_mtop = tab.clone();
    let t_mtop_cond = tab.clone();

    let st_rec = st.clone();
    let t_rec = tab.clone();

    let t_notice = tab.clone();

    let st_vid = st.clone();
    let t_vid = tab.clone();
    let t_vid_cond = tab.clone();
    let mt_vid = mobile_touch.clone();
    let t_kb_pad = tab.clone();

    let st_term = st.clone();
    let t_term = tab.clone();
    let t_term_cond = tab.clone();

    let st_mvm = st.clone();
    let t_mvm = tab.clone();
    let t_mvm_cond = tab.clone();
    let mt_mvm = mobile_touch.clone();

    let st_mexp = st.clone();
    let t_mexp = tab.clone();
    let t_mexp_cond = tab.clone();

    let st_exp = st.clone();
    let t_exp = tab.clone();
    let t_exp_cond = tab.clone();

    let st_disc = st.clone();
    let t_disc = tab.clone();

    let st_info = st.clone();
    let t_info = tab.clone();
    let t_info_cond = tab.clone();

    let st_res = st.clone();
    let t_res = tab.clone();
    let t_res_cond = tab.clone();

    let st_tun = st.clone();
    let t_tun = tab.clone();
    let t_tun_cond = tab.clone();

    let st_files = st.clone();
    let t_files = tab.clone();
    let t_files_cond = tab.clone();

    let st_mhelp = st.clone();
    let t_mhelp = tab.clone();
    let t_mhelp_cond = tab.clone();

    let st_mmore = st.clone();
    let t_mmore = tab.clone();
    let t_mmore_cond = tab.clone();

    let st_mbot = st.clone();
    let t_mbot = tab.clone();
    let t_mbot_cond = tab.clone();

    view()
        .flex_1()
        .bg(move || Palette::for_dark(dark.get()).canvas_bg)
        // 1. Desktop top remote toolbar (mobile uses clean RustDesk-style bottom bar instead)
        .child(when(
            move || !mobile && !t_tb_cond.toolbar_collapsed.get(),
            move || {
                let s = st_tb.clone();
                let t = t_tb.clone();
                dynamic(move || {
                    let pal = Palette::for_dark(s.dark_mode.get());
                    desktop_toolbar(s.clone(), t.clone(), pal)
                })
            },
        ))
        // 2. Desktop expandable shortcuts bar
        .child(when(
            move || !mobile && !t_sc_cond.toolbar_collapsed.get() && t_sc_cond.show_shortcuts.get(),
            move || {
                let s = st_sc.clone();
                let t = t_sc.clone();
                dynamic(move || {
                    let pal = Palette::for_dark(s.dark_mode.get());
                    desktop_shortcuts_bar(s.clone(), t.clone(), pal)
                })
            },
        ))
        // 3. Mobile Input-Active top shortcut & live Android IME bar
        .child(when(
            move || {
                mobile
                    && t_mtop_cond.terminal_mode.get() != TerminalMode::Full
                    && t_mtop_cond.mobile_input_active.get()
            },
            move || mobile_shortcut_and_ime_bar(st_mtop.clone(), t_mtop.clone()),
        ))
        // 4. Reconnecting banner (adds top safe-area on mobile when top shortcut bar is hidden)
        .child(dynamic(move || {
            let tr = st_rec.tr();
            let t = t_rec.clone();
            let top_bar_shown = t.mobile_input_active.get();
            t_rec.reconnecting.get().map(|(attempt, delay_secs, reason)| {
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px(px(12.0))
                    .when(mobile && !top_bar_shown, |v| {
                        v.pt_safe_area_plus(px(7.0)).pb(px(7.0))
                    })
                    .when(!mobile || top_bar_shown, |v| v.py(px(7.0)))
                    .bg(rgb(0x92400e))
                    .child(
                        text(tr.reconnecting_banner(attempt, delay_secs, &reason))
                            .flex_1()
                            .text_size(px(12.0))
                            .text_color(rgb(0xfef3c7)),
                    )
                    .child(toolbar_btn(tr.reconnect_now(), true, false, move || {
                        t.handle.reconnect_now();
                    }))
            })
        }))
        // 5. Session notice bar
        .child(dynamic(move || {
            let t = t_notice.clone();
            let top_occupied =
                t.mobile_input_active.get() || t.reconnecting.get().is_some();
            t_notice.notice.get().map(|msg| {
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px(px(12.0))
                    .when(mobile && !top_occupied, |v| {
                        v.pt_safe_area_plus(px(6.0)).pb(px(6.0))
                    })
                    .when(!mobile || top_occupied, |v| v.py(px(6.0)))
                    .bg(rgb(0x1e3a5f))
                    .child(
                        text(msg)
                            .flex_1()
                            .text_size(px(12.0))
                            .text_color(rgb(0xe0f2fe)),
                    )
                    .child(
                        view()
                            .px(px(6.0))
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .cursor(Cursor::Pointer)
                            .hover(|s| s.bg(rgba(0xffffff22)))
                            .on_press(move |_: &PressEvent| t.notice.set(None))
                            .child(icon_view(Icon::Close, 13.0, rgb(0xe0f2fe))),
                    )
            })
        }))
        // 6. Main workspace: stable video canvas + stable native terminal + overlays
        .child(
            view()
                .flex_1()
                .flex_row()
                .relative()
                .overflow_hidden()
                .pb(move || {
                    if mobile && t_kb_pad.mobile_input_active.get() {
                        keyboard_height()
                    } else {
                        px(0.0)
                    }
                })
                .child(
                    view()
                        .flex_1()
                        .h_full()
                        .relative()
                        // Video surface mounts ONCE per session (hidden via display:none in Full
                        // terminal mode so wgpu pipeline/textures and mobile cursor stay alive!)
                        .child(
                            view()
                                .flex_1()
                                .w_full()
                                .h_full()
                                .style_when(
                                    move || t_vid_cond.terminal_mode.get() == TerminalMode::Full,
                                    |s| s.hidden(),
                                )
                                .accessibility_elements_hidden(move || {
                                    t_vid_cond.terminal_mode.get() == TerminalMode::Full
                                })
                                .child(video_surface(
                                    st_vid.clone(),
                                    t_vid.clone(),
                                    mobile,
                                    mt_vid.clone(),
                                )),
                        )
                        // Native Terminal mounts ONCE while open and preserves buffer across Split <-> Full!
                        .child(when(
                            move || t_term_cond.terminal_mode.get() != TerminalMode::Closed,
                            move || terminal_panel(st_term.clone(), t_term.clone(), mobile),
                        ))
                        // Mobile floating virtual mouse wheel (`^ / ≡ / v`) & optional L/R buttons
                        .child(when(
                            move || {
                                mobile
                                    && (t_mvm_cond.mobile_show_virtual_mouse.get()
                                        || t_mvm_cond.mobile_show_lr_buttons.get())
                                    && t_mvm_cond.terminal_mode.get() != TerminalMode::Full
                                    && !t_mvm_cond.show_files.get()
                                    && t_mvm_cond.disconnected.get().is_none()
                            },
                            move || {
                                dynamic({
                                    let s = st_mvm.clone();
                                    let t = t_mvm.clone();
                                    let mt_opt = mt_mvm.clone();
                                    move || {
                                        mt_opt.clone().map(|mt| {
                                            mobile_floating_virtual_mouse(s.clone(), t.clone(), mt)
                                        })
                                    }
                                })
                            },
                        ))
                        // Mobile floating dark-glass expand pill when dock is collapsed
                        .child(when(
                            move || {
                                mobile
                                    && !t_mexp_cond.mobile_toolbar_expanded.get()
                                    && !t_mexp_cond.mobile_input_active.get()
                                    && t_mexp_cond.terminal_mode.get() != TerminalMode::Full
                                    && !t_mexp_cond.show_files.get()
                                    && t_mexp_cond.disconnected.get().is_none()
                            },
                            move || mobile_floating_expand_button(st_mexp.clone(), t_mexp.clone()),
                        ))
                        // Desktop centered top pull-tab when toolbar is collapsed (never blocks remote top-left tabs)
                        .child(when(
                            move || !mobile && t_exp_cond.toolbar_collapsed.get(),
                            move || {
                                let t = t_exp.clone();
                                let lang = st_exp.language;
                                view()
                                    .absolute()
                                    .top(px(4.0))
                                    .left_0()
                                    .right_0()
                                    .items_center()
                                    .pointer_events(PointerEvents::BoxNone)
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .px(px(12.0))
                                            .h(px(26.0))
                                            .rounded(px(999.0))
                                            .bg(rgba(0x0f172ae0))
                                            .border_1()
                                            .border_color(rgba(0xffffff2e))
                                            .shadow_md()
                                            .cursor(Cursor::Pointer)
                                            .hover(|s| s.bg(rgb(0x1e293b)))
                                            .active(|s| s.opacity(0.75))
                                            .role(AccessibilityRole::Button)
                                            .on_press(move |_: &PressEvent| {
                                                t.toolbar_collapsed.set(false)
                                            })
                                            .child(icon_view(Icon::ChevronDown, 13.0, rgb(0xe2e8f0)))
                                            .child(
                                                text(move || {
                                                    crate::i18n::Tr(lang.get())
                                                        .viewer_expand_toolbar()
                                                })
                                                .text_size(px(11.5))
                                                .font_weight(WEIGHT_REGULAR)
                                                .text_color(rgb(0xf8fafc)),
                                            ),
                                    )
                            },
                        ))
                        // Disconnected overlay
                        .child(dynamic(move || {
                            let pal = Palette::for_dark(st_disc.dark_mode.get());
                            let tr = st_disc.tr();
                            let st_c = st_disc.clone();
                            let disc_id = t_disc.id;
                            t_disc.disconnected.get().map(|reason| {
                                view()
                                    .absolute()
                                    .inset_0()
                                    .bg(rgba(0x090d16cc))
                                    .items_center()
                                    .justify_center()
                                    .p(px(20.0))
                                    .child(
                                        view()
                                            .max_w(px(380.0))
                                            .p(px(20.0))
                                            .rounded(px(14.0))
                                            .bg(pal.surface)
                                            .border_1()
                                            .border_color(pal.border)
                                            .shadow_xl()
                                            .items_center()
                                            .gap_3()
                                            .child(
                                                text(reason)
                                                    .text_size(px(13.5))
                                                    .text_color(pal.fg),
                                            )
                                            .child(action_btn(
                                                tr.close(),
                                                pal.primary,
                                                pal.primary_fg,
                                                None,
                                                move || st_c.close_session(disc_id),
                                            )),
                                    )
                            })
                        })),
                )
                // Mobile Mouse Mode & Gesture Guide floating card (above glass pill dock, no video bounce)
                .child(when(
                    move || {
                        mobile
                            && t_mhelp_cond.mobile_gesture_help.get()
                            && t_mhelp_cond.terminal_mode.get() != TerminalMode::Full
                            && !t_mhelp_cond.show_files.get()
                            && t_mhelp_cond.disconnected.get().is_none()
                    },
                    move || {
                        let s = st_mhelp.clone();
                        let t = t_mhelp.clone();
                        view()
                            .absolute()
                            .bottom_0()
                            .left_0()
                            .right_0()
                            .px(px(10.0))
                            .pb_safe_area_plus(px(66.0))
                            .pointer_events(PointerEvents::BoxNone)
                            .child(dynamic(move || {
                                mobile_gesture_help_sheet(s.clone(), t.clone())
                            }))
                    },
                ))
                // Mobile More Actions floating card (`⋮`)
                .child(when(
                    move || {
                        mobile
                            && t_mmore_cond.mobile_more_menu.get()
                            && t_mmore_cond.terminal_mode.get() != TerminalMode::Full
                            && !t_mmore_cond.show_files.get()
                            && t_mmore_cond.disconnected.get().is_none()
                    },
                    move || {
                        let s = st_mmore.clone();
                        let t = t_mmore.clone();
                        view()
                            .absolute()
                            .bottom_0()
                            .left_0()
                            .right_0()
                            .px(px(10.0))
                            .pb_safe_area_plus(px(66.0))
                            .pointer_events(PointerEvents::BoxNone)
                            .child(dynamic(move || {
                                let pal = Palette::for_dark(s.dark_mode.get());
                                mobile_more_sheet(s.clone(), t.clone(), pal)
                            }))
                    },
                ))
                // Mobile RelayDesk floating dark-glass pill dock (full-bleed video canvas behind it)
                .child(when(
                    move || {
                        mobile
                            && t_mbot_cond.mobile_toolbar_expanded.get()
                            && !t_mbot_cond.mobile_input_active.get()
                            && t_mbot_cond.terminal_mode.get() != TerminalMode::Full
                            && !t_mbot_cond.show_files.get()
                            && t_mbot_cond.disconnected.get().is_none()
                    },
                    move || {
                        let s = st_mbot.clone();
                        let t = t_mbot.clone();
                        view()
                            .absolute()
                            .bottom_0()
                            .left_0()
                            .right_0()
                            .pointer_events(PointerEvents::BoxNone)
                            .child(dynamic(move || mobile_bottom_bar(s.clone(), t.clone())))
                    },
                ))
                // Connection details popover
                .child(when(
                    move || {
                        t_info_cond.show_conn_info.get()
                            && (!mobile
                                || (!t_info_cond.show_files.get()
                                    && t_info_cond.terminal_mode.get() != TerminalMode::Full
                                    && t_info_cond.disconnected.get().is_none()))
                    },
                    move || {
                        let s = st_info.clone();
                        let t = t_info.clone();
                        dynamic(move || {
                            let pal = Palette::for_dark(s.dark_mode.get());
                            connection_info_popover(t.clone(), s.tr(), pal, mobile)
                        })
                    },
                ))
                // Resolution picker popover
                .child(when(
                    move || {
                        t_res_cond.show_res_menu.get()
                            && (!mobile
                                || (!t_res_cond.show_files.get()
                                    && t_res_cond.terminal_mode.get() != TerminalMode::Full
                                    && t_res_cond.disconnected.get().is_none()))
                    },
                    move || {
                        let s = st_res.clone();
                        let t = t_res.clone();
                        dynamic(move || {
                            let pal = Palette::for_dark(s.dark_mode.get());
                            resolution_popover(t.clone(), s.tr(), pal, mobile)
                        })
                    },
                ))
                // Desktop-only TCP Tunnels popover (Android omits local TCP port forwarding)
                .child(when(
                    move || !mobile && t_tun_cond.show_tunnels.get(),
                    move || tunnels_popover(st_tun.clone(), t_tun.clone(), mobile),
                ))
                // Remote Files Drawer (mkdir input mounted ONCE; entries & transfers update locally)
                .child(when(
                    move || t_files_cond.show_files.get(),
                    move || files_drawer(st_files.clone(), t_files.clone(), mobile),
                )),
        )
}

fn desktop_toolbar(st: AppState, tab: SessionTab, pal: Palette) -> impl IntoElement {
    let tr = st.tr();
    let title = tab.title.get();
    let rtt = tab.rtt_ms.get();
    let fps = tab.fps.get();
    let connected = tab.connected.get();
    let (rw, rh) = tab.remote_size.get();
    let displays = tab.displays.get();
    let active_disp = tab.active_display.get();
    let display_open = tab.show_res_menu.get();
    let term_open = tab.terminal_mode.get() != TerminalMode::Closed;
    let files_open = tab.show_files.get();
    let tunnels_open = tab.show_tunnels.get();
    let shortcuts_open = tab.show_shortcuts.get();
    let is_full = tab.fullscreen.get();
    let active_xfers = tab.active_transfer_count();

    let pill_color = if !connected {
        rgb(0x94a3b8)
    } else if rtt <= 40 {
        rgb(0x22c55e)
    } else if rtt <= 120 {
        rgb(0xf59e0b)
    } else {
        rgb(0xef4444)
    };

    let t_info = tab.clone();
    let t_disp = tab.clone();
    let t_keys = tab.clone();
    let t_term = tab.clone();
    let t_tun = tab.clone();
    let t_files = tab.clone();
    let t_full = tab.clone();
    let t_coll = tab.clone();
    let st_disc = st.clone();
    let disc_id = tab.id;

    let display_label = if rw > 0 && rh > 0 {
        format!("{} · {rw}×{rh}", tr.viewer_display())
    } else {
        tr.viewer_display().to_string()
    };

    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_2()
        .px(px(10.0))
        .py(px(6.0))
        .bg(pal.toolbar_bg)
        .border_b_1()
        .border_color(pal.toolbar_border)
        // Left: Session title + live health pill + multi-monitor switch
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(icon_view(Icon::Monitor, 15.0, rgb(0x93c5fd)))
                .child(
                    text(title)
                        .text_size(px(13.0))
                        .font_weight(WEIGHT_HEADING)
                        .text_color(rgb(0xf8fafc)),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .px(px(8.0))
                        .h(px(26.0))
                        .rounded(px(999.0))
                        .bg(rgb(0x243044))
                        .cursor(Cursor::Pointer)
                        .hover(|s| s.bg(rgb(0x334155)))
                        .active(|s| s.opacity(0.75))
                        .tooltip(tip(tr.tip_conn_info()))
                        .on_press(move |_: &PressEvent| {
                            t_info.show_conn_info.update(|v| *v = !*v);
                            t_info.show_res_menu.set(false);
                            t_info.show_tunnels.set(false);
                        })
                        .child(view().size(px(7.0)).rounded(px(999.0)).bg(pill_color))
                        .child(
                            text(if connected {
                                format!("{rtt}ms · {:.0}fps", fps)
                            } else {
                                tr.connecting().to_string()
                            })
                            .text_size(px(11.5))
                            .text_color(rgb(0xe2e8f0)),
                        ),
                )
                .children((displays.len() > 1).then(|| {
                    view().flex_row().gap_1().children(displays.iter().map(|d| {
                        let idx = d.index;
                        let t_d = tab.clone();
                        toolbar_btn(tr.monitor_label(idx), idx == active_disp, false, move || {
                            t_d.active_display.set(idx);
                            t_d.handle.select_display(idx);
                        })
                    }))
                })),
        )
        // Right: Clean icon + label single-row action strip (never wraps at 1160px or 125% laptop DPI)
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(5.0))
                .child(
                    toolbar_icon_btn(Icon::Sliders, display_label, display_open, false, move || {
                        t_disp.show_res_menu.update(|v| *v = !*v);
                        t_disp.show_conn_info.set(false);
                        t_disp.show_tunnels.set(false);
                    })
                    .tooltip(tip(tr.tip_display_menu())),
                )
                .child(toolbar_icon_btn(
                    Icon::Keyboard,
                    tr.viewer_keys(),
                    shortcuts_open,
                    false,
                    move || {
                        t_keys.show_shortcuts.update(|v| *v = !*v);
                    },
                ))
                .child(toolbar_icon_btn(
                    Icon::Folder,
                    if active_xfers > 0 {
                        format!("{} ({active_xfers})", tr.viewer_files())
                    } else {
                        tr.viewer_files().to_string()
                    },
                    files_open,
                    false,
                    move || {
                        let opening = !t_files.show_files.get_untracked();
                        t_files.show_files.set(opening);
                        if opening && t_files.remote_entries.get_untracked().is_empty() {
                            t_files.files_loading.set(true);
                            t_files
                                .handle
                                .list_files(t_files.remote_path.get_untracked());
                        }
                    },
                ))
                .child(toolbar_icon_btn(
                    Icon::Terminal,
                    tr.viewer_terminal(),
                    term_open,
                    false,
                    move || {
                        let next = if t_term.terminal_mode.get_untracked() == TerminalMode::Closed
                        {
                            TerminalMode::Split
                        } else {
                            TerminalMode::Closed
                        };
                        t_term.set_terminal_mode(next);
                    },
                ))
                .child(toolbar_btn(
                    tr.viewer_tunnels(),
                    tunnels_open,
                    false,
                    move || {
                        t_tun.show_tunnels.update(|v| *v = !*v);
                        t_tun.show_conn_info.set(false);
                        t_tun.show_res_menu.set(false);
                    },
                ))
                .child(toolbar_square_icon_btn(
                    if is_full {
                        Icon::Minimize
                    } else {
                        Icon::Maximize
                    },
                    is_full,
                    tr.viewer_fullscreen(is_full),
                    move || {
                        let next = !t_full.fullscreen.get_untracked();
                        t_full.fullscreen.set(next);
                    },
                ))
                .child(toolbar_square_icon_btn(
                    Icon::ChevronUp,
                    false,
                    tr.tip_collapse_bar(),
                    move || {
                        t_coll.toolbar_collapsed.set(true);
                    },
                ))
                .child(toolbar_btn(tr.viewer_disconnect(), false, true, move || {
                    st_disc.close_session(disc_id);
                })),
        )
}

fn desktop_shortcuts_bar(st: AppState, tab: SessionTab, pal: Palette) -> impl IntoElement {
    let tr = st.tr();
    let grab_on = tab.key_grab_enabled.get();
    let supports_grab = st.bridge.supports_key_grab();
    let t_grab = tab.clone();

    let send_combo = |keys: Vec<UnifiedKeyCode>| {
        let h = tab.handle.clone();
        move || h.send_key_combo(keys.clone())
    };
    let h_cad = tab.handle.clone();

    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_1()
        .px(px(10.0))
        .py(px(5.0))
        .bg(rgb(0x162032))
        .border_b_1()
        .border_color(pal.toolbar_border)
        .child(
            text(tr.send_shortcut())
                .text_size(px(11.5))
                .text_color(rgb(0x94a3b8)),
        )
        .child(toolbar_btn("Ctrl+Alt+Del", false, false, move || {
            h_cad.send_control(ControlMsg::SendCtrlAltDel);
        }))
        .child(toolbar_btn(
            tr.shortcut_taskmgr(),
            false,
            false,
            send_combo(vec![
                UnifiedKeyCode::ControlLeft,
                UnifiedKeyCode::ShiftLeft,
                UnifiedKeyCode::Escape,
            ]),
        ))
        .child(toolbar_btn(
            "Win+L",
            false,
            false,
            send_combo(vec![UnifiedKeyCode::MetaLeft, UnifiedKeyCode::KeyL]),
        ))
        .child(toolbar_btn(
            "Win+D",
            false,
            false,
            send_combo(vec![UnifiedKeyCode::MetaLeft, UnifiedKeyCode::KeyD]),
        ))
        .child(toolbar_btn(
            "Win+E",
            false,
            false,
            send_combo(vec![UnifiedKeyCode::MetaLeft, UnifiedKeyCode::KeyE]),
        ))
        .child(toolbar_btn(
            "Win+R",
            false,
            false,
            send_combo(vec![UnifiedKeyCode::MetaLeft, UnifiedKeyCode::KeyR]),
        ))
        .child(toolbar_btn(
            "Alt+Tab",
            false,
            false,
            send_combo(vec![UnifiedKeyCode::AltLeft, UnifiedKeyCode::Tab]),
        ))
        .child(toolbar_btn(
            tr.shortcut_prtsc(),
            false,
            false,
            send_combo(vec![UnifiedKeyCode::PrintScreen]),
        ))
        .children(supports_grab.then(|| {
            toolbar_btn(tr.grab_system_keys(), grab_on, false, move || {
                t_grab.key_grab_enabled.update(|v| *v = !*v);
            })
        }))
}

fn video_surface(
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
            tab.terminal_mode.get_untracked() != TerminalMode::Closed,
        ));
        let st_vis = st.clone();
        let t_vis = tab.clone();
        let is_vis = Rc::clone(&input_state);
        effect(move || {
            let settings_open = st_vis.settings_open.get();
            let is_active = st_vis.active_tab.get() == Some(t_vis.id);
            let blocked = t_vis.has_desktop_blocking_overlay(settings_open);
            let term_open = t_vis.terminal_mode.get() != TerminalMode::Closed;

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
            let vp = VideoViewportRect::compute(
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
            let (cx, cy) = VideoViewportRect::clamp_pan(
                w,
                h,
                pixel_ratio().max(1.0),
                rw,
                rh,
                mode,
                zoom,
                px_cur,
                py_cur,
            );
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
        // - PC desktop uses remote OS's input method (forwards physical scan code even if local IME is active).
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
        // Underlying wgpu zero-readback GPU surface
        .child(
            gpu_view()
                .flex_1()
                .w_full()
                .h_full()
                .renderer(move || RemoteVideoRenderer::new(Arc::clone(&hub))),
        )
}

fn terminal_panel(st: AppState, tab: SessionTab, mobile: bool) -> impl IntoElement {
    let lang = st.language;
    let app_owner = st.app_owner;
    let mode_sig = tab.terminal_mode;
    let t_hdr = tab.clone();
    let t_data = tab.clone();
    let t_resize = tab.clone();
    let t_flush = tab.clone();
    let t_quick = tab.clone();

    // Wait for `nsh_base::terminal()` to mount & bind `term_ref`, then replay any buffered
    // shell output (initial banner/prompt or history across close/reopen) and focus input.
    // Tie the retry loop to `Owner::current()` with a mount flag so rapid close/reopen cancels
    // stale loops before they can call `reset()` on a fresh terminal.
    let term_mounted = Rc::new(Cell::new(true));
    let tm_clean = Rc::clone(&term_mounted);
    cleanup(move || tm_clean.set(false));
    let tm_task = Rc::clone(&term_mounted);
    Owner::current().run(|| {
        spawn(async move {
            for _ in 0..30 {
                if !tm_task.get() || t_flush.closing.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                if t_flush.hydrate_mounted_terminal() {
                    if tm_task.get() {
                        t_flush.focus_terminal();
                    }
                    break;
                }
                next_frame().await;
            }
        });
    });

    // Explicit dark terminal palette so text NEVER falls back to Light Mode's dark foreground
    // (`#09090b`) on our fixed dark `#0b0f17` terminal canvas!
    let mut dark_term_palette = nsh_base::TerminalPalette::default();
    dark_term_palette.foreground = Some(rgb(0xe2e8f0).into());
    dark_term_palette.background = Some(rgb(0x0b0f17).into());

    // Reactive height + flex_grow keep `nsh_base::terminal()` mounted across Split <-> Full!
    view()
        .w_full()
        .min_h(px(0.0))
        .overflow_hidden()
        .flex_grow(move || {
            if mode_sig.get() == TerminalMode::Full {
                1.0_f32
            } else {
                0.0_f32
            }
        })
        .h(move || {
            if mode_sig.get() == TerminalMode::Full {
                auto()
            } else {
                px(300.0).into()
            }
        })
        .bg(rgb(0x0b0f17))
        .border_t_1()
        .border_color(rgb(0x263244))
        // Terminal header updates independently without touching the Terminal widget below
        .child(dynamic(move || {
            let tr = crate::i18n::Tr(lang.get());
            let full = mode_sig.get() == TerminalMode::Full;
            let exit_msg = t_hdr.term_exit_msg.get();
            let t_restart = t_hdr.clone();
            let t_full = t_hdr.clone();
            let t_close = t_hdr.clone();
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(10.0))
                .when(mobile, |v| v.pt_safe_area_plus(px(6.0)).pb(px(6.0)))
                .when(!mobile, |v| v.py(px(5.0)))
                .bg(rgb(0x111827))
                .border_b_1()
                .border_color(rgb(0x263244))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(icon_view(Icon::Terminal, 14.0, rgb(0x60a5fa)))
                        .child(
                            text(tr.terminal_title())
                                .text_size(px(12.0))
                                .font_weight(WEIGHT_HEADING)
                                .text_color(rgb(0xf8fafc)),
                        )
                        .children(exit_msg.map(|m| {
                            text(m).text_size(px(11.5)).text_color(rgb(0xfbbf24))
                        })),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .child(toolbar_btn(tr.terminal_restart(), false, false, move || {
                            let c = t_restart.term_cols.get_untracked();
                            let r = t_restart.term_rows.get_untracked();
                            t_restart.open_or_restart_terminal(c, r);
                            t_restart.focus_terminal();
                        }))
                        .children((!mobile).then(|| {
                            toolbar_btn(tr.terminal_full(full), full, false, move || {
                                let next = if full {
                                    TerminalMode::Split
                                } else {
                                    TerminalMode::Full
                                };
                                t_full.set_terminal_mode(next);
                            })
                        }))
                        .child(toolbar_btn(tr.close(), false, false, move || {
                            if mobile {
                                dismiss_keyboard();
                            }
                            t_close.set_terminal_mode(TerminalMode::Closed);
                        })),
                )
        }))
        // Built-in NSH cross-platform Terminal (mounted ONCE for the terminal session lifetime!)
        .child(
            nsh_base::terminal()
                .component_ref(&tab.term_ref)
                .palette(dark_term_palette)
                .send_composing(mobile)
                .flex_1()
                .min_h(px(0.0))
                .px(px(8.0))
                .py(px(6.0))
                .font_size(px(13.0))
                .line_height(px(18.0))
                .on_data(move |data: &SharedString| {
                    let tid = t_data.term_id.get_untracked();
                    if tid > 0 {
                        t_data
                            .handle
                            .terminal_input(tid, data.as_bytes().to_vec());
                    }
                })
                .on_resize(move |ev: &TerminalEvent| {
                    if let TerminalEvent::Resize(cols, rows) = *ev {
                        let c = cols.clamp(20, 400) as u16;
                        let r = rows.clamp(6, 200) as u16;
                        t_resize.term_cols.set(c);
                        t_resize.term_rows.set(r);
                        let tid = t_resize.term_id.get_untracked();
                        if tid > 0 && t_resize.term_open_sent.get_untracked() {
                            t_resize.handle.terminal_resize(tid, c, r);
                        }
                    }
                }),
        )
        // Mobile-only Terminal Quick-Key Strip (sits right above Android soft keyboard or bottom safe area)
        .children(mobile.then(move || {
            let keys: [(&'static str, &'static [u8], bool); 13] = [
                ("↵", b"\r", true),
                ("Esc", b"\x1b", false),
                ("Tab", b"\t", false),
                ("Ctrl+C", b"\x03", true),
                ("Ctrl+D", b"\x04", true),
                ("Ctrl+L", b"\x0c", false),
                ("↑", b"\x1b[A", false),
                ("↓", b"\x1b[B", false),
                ("←", b"\x1b[D", false),
                ("→", b"\x1b[C", false),
                ("|", b"|", false),
                ("/", b"/", false),
                ("~", b"~", false),
            ];
            let t_kb = t_quick.clone();
            let t_paste = t_quick.clone();
            view()
                .w_full()
                .bg(rgb(0x0f172a))
                .border_t_1()
                .border_color(rgb(0x263244))
                .pb(move || {
                    let kh = keyboard_height().0;
                    if kh > 1.0 {
                        px(kh)
                    } else {
                        safe_area().bottom
                    }
                })
                .child(
                    scroll()
                        .horizontal()
                        .keyboard_taps(KeyboardTaps::Always)
                        .keyboard_dismiss_mode(KeyboardDismissMode::None)
                        .px(px(8.0))
                        .py(px(6.0))
                        .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            // Explicit Keyboard focus button so Android soft keyboard can always be summoned
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .h(px(30.0))
                                    .px(px(10.0))
                                    .rounded(px(7.0))
                                    .bg(rgba(0x2563ebcc))
                                    .active(|s| s.opacity(0.75))
                                    .role(AccessibilityRole::Button)
                                    .on_press(move |_: &PressEvent| {
                                        t_kb.focus_terminal();
                                    })
                                    .child(icon_view(Icon::Keyboard, 13.5, rgb(0xffffff)))
                                    .child(
                                        text(move || {
                                            crate::i18n::Tr(lang.get()).pick("键盘", "Keys")
                                        })
                                        .text_size(px(12.0))
                                        .font_weight(WEIGHT_REGULAR)
                                        .text_color(rgb(0xffffff)),
                                    ),
                            )
                            .children(keys.into_iter().map(move |(label, bytes, clear_ime)| {
                                let t_k = t_quick.clone();
                                view()
                                    .h(px(30.0))
                                    .min_w(px(34.0))
                                    .px(px(10.0))
                                    .rounded(px(7.0))
                                    .bg(rgba(0xffffff18))
                                    .border_1()
                                    .border_color(rgba(0xffffff18))
                                    .items_center()
                                    .justify_center()
                                    .active(|s| s.bg(rgb(0x2563eb)))
                                    .role(AccessibilityRole::Button)
                                    .on_press(move |_: &PressEvent| {
                                        let tid = t_k.term_id.get_untracked();
                                        if tid > 0 {
                                            t_k.handle.terminal_input(tid, bytes.to_vec());
                                            if clear_ime {
                                                t_k.clear_terminal_input();
                                            }
                                        }
                                    })
                                    .child(
                                        text(label)
                                            .text_size(px(12.0))
                                            .font_weight(WEIGHT_REGULAR)
                                            .text_color(rgb(0xf8fafc)),
                                    )
                            }))
                            .child(
                                view()
                                    .h(px(30.0))
                                    .px(px(10.0))
                                    .rounded(px(7.0))
                                    .bg(rgba(0xffffff18))
                                    .border_1()
                                    .border_color(rgba(0xffffff18))
                                    .items_center()
                                    .justify_center()
                                    .active(|s| s.bg(rgb(0x2563eb)))
                                    .role(AccessibilityRole::Button)
                                    .on_press(move |_: &PressEvent| {
                                        let t = t_paste.clone();
                                        app_owner.run(|| {
                                            spawn(async move {
                                                let tid = t.term_id.get_untracked();
                                                if tid > 0 {
                                                    let txt = clipboard_text().await;
                                                    if !txt.is_empty() {
                                                        t.handle.terminal_input(
                                                            tid,
                                                            txt.into_bytes(),
                                                        );
                                                    }
                                                }
                                            });
                                        });
                                    })
                                    .child(
                                        text(move || {
                                            crate::i18n::Tr(lang.get()).pick("粘贴", "Paste")
                                        })
                                        .text_size(px(12.0))
                                        .font_weight(WEIGHT_REGULAR)
                                        .text_color(rgb(0xf8fafc)),
                                    ),
                            ),
                    ),
                )
        }))
}

fn connection_info_popover(
    tab: SessionTab,
    tr: crate::i18n::Tr,
    pal: Palette,
    mobile: bool,
) -> impl IntoElement {
    let (rw, rh) = tab.remote_size.get();
    let t_close = tab.clone();
    let card = view()
        .when(!mobile, |v| v.w(px(280.0)))
        .when(mobile, |v| v.w_full())
        .p(px(14.0))
        .rounded(px(12.0))
        .bg(pal.surface)
        .border_1()
        .border_color(pal.border)
        .shadow_xl()
        .gap_2()
        .child(popover_header(tr.conn_info_title(), pal, move || {
            t_close.show_conn_info.set(false);
        }))
        .child(kv_row(
            tr.conn_transport(),
            tr.transport_label(tab.transport.get()).to_string(),
            pal,
        ))
        .child(kv_row(tr.conn_decoder(), tab.decoder_backend.get(), pal))
        .child(kv_row(tr.conn_resolution(), format!("{rw}×{rh}"), pal))
        .child(kv_row(
            tr.conn_fps_rtt(),
            format!("{:.1} fps / {} ms", tab.fps.get(), tab.rtt_ms.get()),
            pal,
        ))
        .child(kv_row(
            tr.conn_bitrate(),
            format!("{} kbps", tab.kbps.get()),
            pal,
        ));

    view()
        .absolute()
        .when(mobile, |v| {
            v.top_0()
                .left(px(12.0))
                .right(px(12.0))
                .pt_safe_area_plus(px(8.0))
                .pointer_events(PointerEvents::BoxNone)
        })
        .when(!mobile, |v| v.top(px(8.0)).left(px(12.0)))
        .child(card)
}

fn resolution_popover(
    tab: SessionTab,
    tr: crate::i18n::Tr,
    pal: Palette,
    mobile: bool,
) -> impl IntoElement {
    use relaydesk_core::viewer::QualityPreset;
    let modes = tab.modes.get();
    let (cur_w, cur_h) = tab.remote_size.get();
    let is_headless = tab.is_headless.get();
    let init_res = tab.initial_res.get();
    let cur_preset = tab.quality_preset.get();
    let cur_scale = tab.scale_mode.get();
    let (cw, ch) = tab.canvas_bounds.get();
    let scale = pixel_ratio().max(1.0);
    let local_w = (cw * scale).round() as u32;
    let local_h = (ch * scale).round() as u32;
    let best_match = choose_best_resolution(&modes, local_w, local_h);

    let t_close = tab.clone();
    let t_match = tab.clone();
    let t_restore = tab.clone();
    let t_fit = tab.clone();
    let t_orig = tab.clone();
    let t_idr = tab.clone();

    let presets = [
        QualityPreset::AutoAbr,
        QualityPreset::Smooth,
        QualityPreset::Balanced,
        QualityPreset::High,
    ];

    let card = view()
        .when(!mobile, |v| v.w(px(310.0)))
        .when(mobile, |v| v.w_full())
        .max_h(px(480.0))
        .p(px(14.0))
        .rounded(px(12.0))
        .bg(pal.surface)
        .border_1()
        .border_color(pal.border)
        .shadow_xl()
        .gap_3()
        .child(popover_header(
            if mobile {
                tr.resolution_title()
            } else {
                tr.mobile_display_settings()
            },
            pal,
            move || {
                t_close.show_res_menu.set(false);
            },
        ))
        // Desktop-only grouped Quality + Scale controls (replaces cryptic bare toolbar pills)
        .children((!mobile).then(|| {
            view()
                .gap_2()
                .child(
                    view()
                        .gap_1()
                        .child(
                            text(tr.display_quality_section())
                                .text_size(px(11.5))
                                .text_color(pal.muted),
                        )
                        .child(view().flex_row().gap_1().children(presets.into_iter().map(
                            |p| {
                                let active = p == cur_preset;
                                let t_q = tab.clone();
                                action_btn(
                                    tr.quality_short(p),
                                    if active { pal.primary } else { pal.surface_alt },
                                    if active { pal.primary_fg } else { pal.fg },
                                    if active { None } else { Some(pal.border) },
                                    move || {
                                        t_q.quality_preset.set(p);
                                        t_q.handle.set_quality_preset(p);
                                    },
                                )
                                .flex_1()
                            },
                        ))),
                )
                .child(
                    view()
                        .gap_1()
                        .child(
                            text(tr.display_scale_section())
                                .text_size(px(11.5))
                                .text_color(pal.muted),
                        )
                        .child(
                            view()
                                .flex_row()
                                .gap_1()
                                .child(
                                    action_btn(
                                        tr.viewer_fit(),
                                        if cur_scale == ScaleMode::Fit {
                                            pal.primary
                                        } else {
                                            pal.surface_alt
                                        },
                                        if cur_scale == ScaleMode::Fit {
                                            pal.primary_fg
                                        } else {
                                            pal.fg
                                        },
                                        if cur_scale == ScaleMode::Fit {
                                            None
                                        } else {
                                            Some(pal.border)
                                        },
                                        move || {
                                            t_fit.scale_mode.set(ScaleMode::Fit);
                                            t_fit.zoom.set(1.0);
                                            t_fit.pan_x.set(0.0);
                                            t_fit.pan_y.set(0.0);
                                            t_fit.sync_video_transform();
                                        },
                                    )
                                    .flex_1(),
                                )
                                .child(
                                    action_btn(
                                        tr.viewer_original(),
                                        if cur_scale == ScaleMode::Original1to1 {
                                            pal.primary
                                        } else {
                                            pal.surface_alt
                                        },
                                        if cur_scale == ScaleMode::Original1to1 {
                                            pal.primary_fg
                                        } else {
                                            pal.fg
                                        },
                                        if cur_scale == ScaleMode::Original1to1 {
                                            None
                                        } else {
                                            Some(pal.border)
                                        },
                                        move || {
                                            t_orig.scale_mode.set(ScaleMode::Original1to1);
                                            t_orig.zoom.set(1.0);
                                            t_orig.pan_x.set(0.0);
                                            t_orig.pan_y.set(0.0);
                                            t_orig.sync_video_transform();
                                        },
                                    )
                                    .flex_1(),
                                ),
                        ),
                )
                .child(view().w_full().h(px(1.0)).bg(pal.border))
        }))
        // Remote resolution picker
        .child(
            view()
                .gap_2()
                .children((!mobile).then(|| {
                    text(tr.resolution_title())
                        .text_size(px(11.5))
                        .text_color(pal.muted)
                }))
                .children(best_match.map(|m| {
                    action_btn(
                        tr.resolution_match_local(m.width, m.height),
                        pal.primary,
                        pal.primary_fg,
                        None,
                        move || {
                            t_match.handle.set_resolution(m.width, m.height);
                            t_match.show_res_menu.set(false);
                        },
                    )
                }))
                .children(init_res.filter(|&(w, h)| (w, h) != (cur_w, cur_h)).map(|(w, h)| {
                    action_btn(
                        tr.resolution_restore(w, h),
                        pal.surface_alt,
                        pal.fg,
                        Some(pal.border),
                        move || {
                            t_restore.handle.set_resolution(w, h);
                            t_restore.show_res_menu.set(false);
                        },
                    )
                }))
                .children((!modes.is_empty()).then(|| {
                    scroll().max_h(px(180.0)).child(
                        view().gap_1().children(modes.iter().map(|m| {
                            let is_cur = m.width == cur_w && m.height == cur_h;
                            let w = m.width;
                            let h = m.height;
                            let t_m = tab.clone();
                            action_btn(
                                format!("{w} × {h}"),
                                if is_cur { pal.badge_bg } else { pal.surface_alt },
                                if is_cur { pal.primary } else { pal.fg },
                                Some(pal.border),
                                move || {
                                    t_m.handle.set_resolution(w, h);
                                    t_m.show_res_menu.set(false);
                                },
                            )
                        })),
                    )
                }))
                .children((is_headless && modes.len() <= 1).then(|| {
                    text(tr.resolution_headless_hint())
                        .text_size(px(11.5))
                        .text_color(pal.warning)
                })),
        )
        // Troubleshooting: Refresh full keyframe (tucked cleanly inside Display menu)
        .children((!mobile).then(|| {
            view()
                .pt(px(4.0))
                .border_t_1()
                .border_color(pal.border)
                .child(action_btn(
                    tr.viewer_keyframe(),
                    pal.surface_alt,
                    pal.fg,
                    Some(pal.border),
                    move || {
                        t_idr.handle.request_keyframe();
                        t_idr.show_res_menu.set(false);
                    },
                ))
        }));

    view()
        .absolute()
        .when(mobile, |v| {
            v.top_0()
                .left(px(12.0))
                .right(px(12.0))
                .pt_safe_area_plus(px(8.0))
                .pointer_events(PointerEvents::BoxNone)
        })
        .when(!mobile, |v| v.top(px(8.0)).right(px(12.0)))
        .child(card)
}

fn tunnels_popover(st: AppState, tab: SessionTab, mobile: bool) -> impl IntoElement {
    let dark = st.dark_mode;
    let lang = st.language;
    let st_add = st.clone();
    let t_close = tab.clone();
    let t_add = tab.clone();
    let t_rules = tab.clone();

    let card = view()
        .when(!mobile, |v| v.w(px(360.0)))
        .when(mobile, |v| v.w_full())
        .max_h(px(420.0))
        .p(px(14.0))
        .rounded(px(12.0))
        .bg(move || Palette::for_dark(dark.get()).surface)
        .border_1()
        .border_color(move || Palette::for_dark(dark.get()).border)
        .shadow_xl()
        .gap_3()
        .child(dynamic(move || {
            let pal = Palette::for_dark(dark.get());
            let tr = crate::i18n::Tr(lang.get());
            let t = t_close.clone();
            popover_header(tr.tunnels_title(), pal, move || t.show_tunnels.set(false))
        }))
        // Statically mounted inputs so traffic byte updates never drop focus
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .child(styled_input(tab.tunnel_local_port, "Local", false, dark).w(px(76.0)))
                .child(styled_input(tab.tunnel_target_host, "127.0.0.1", false, dark).flex_1())
                .child(styled_input(tab.tunnel_target_port, "Port", false, dark).w(px(72.0))),
        )
        .child(action_btn(
            move || crate::i18n::Tr(lang.get()).tunnel_add(),
            move || Palette::for_dark(dark.get()).primary,
            rgb(0xffffff),
            None,
            move || {
                let tr = crate::i18n::Tr(st_add.language.get_untracked());
                let lp_raw = t_add.tunnel_local_port.get_untracked();
                let lp = lp_raw.trim().parse::<u16>().ok().filter(|&p| p > 0);
                let host_raw = t_add.tunnel_target_host.get_untracked();
                let host = if host_raw.trim().is_empty() {
                    "127.0.0.1".to_string()
                } else {
                    host_raw.trim().to_string()
                };
                let tp_raw = t_add.tunnel_target_port.get_untracked();
                let tp = tp_raw.trim().parse::<u16>().ok().filter(|&p| p > 0);
                match (lp, tp) {
                    (Some(lp), Some(tp)) => {
                        t_add.handle.add_tunnel(lp, host, tp);
                    }
                    _ => {
                        st_add.show_toast(tr.pick(
                            "请输入有效的本地端口与目标端口（1-65535）",
                            "Enter valid local and target ports (1-65535)",
                        ));
                    }
                }
            },
        ))
        .child(
            scroll().max_h(px(220.0)).child(dynamic(move || {
                let pal = Palette::for_dark(dark.get());
                let tr = crate::i18n::Tr(lang.get());
                let rules = t_rules.tunnels.get();
                view()
                    .gap_2()
                    .children(rules.is_empty().then(|| {
                        text(tr.tunnel_empty())
                            .text_size(px(12.0))
                            .text_color(pal.muted)
                    }))
                    .children(rules.into_iter().map(|r| {
                        let t_rm = t_rules.clone();
                        let rid = r.rule_id;
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .p(px(8.0))
                            .rounded(px(8.0))
                            .bg(pal.surface_alt)
                            .border_1()
                            .border_color(pal.border)
                            .child(
                                view()
                                    .gap(px(2.0))
                                    .child(
                                        text(format!(
                                            "127.0.0.1:{} → {}:{}",
                                            r.local_port, r.target_host, r.target_port
                                        ))
                                        .text_size(px(12.5))
                                        .font_weight(WEIGHT_REGULAR)
                                        .text_color(pal.fg),
                                    )
                                    .child(
                                        text(if tr.is_zh() {
                                            format!(
                                                "活跃 {} · ↑{}B ↓{}B",
                                                r.active_conns, r.bytes_up, r.bytes_down
                                            )
                                        } else {
                                            format!(
                                                "Active {} · ↑{}B ↓{}B",
                                                r.active_conns, r.bytes_up, r.bytes_down
                                            )
                                        })
                                        .text_size(px(11.0))
                                        .text_color(pal.muted),
                                    ),
                            )
                            .child(icon_btn(
                                Icon::Trash,
                                14.0,
                                pal.muted,
                                pal.danger_bg,
                                Some(tr.tip_stop_tunnel()),
                                move || t_rm.handle.remove_tunnel(rid),
                            ))
                    }))
            })),
        );

    view()
        .absolute()
        .when(mobile, |v| {
            v.top_0()
                .left(px(12.0))
                .right(px(12.0))
                .pt_safe_area_plus(px(8.0))
                .pointer_events(PointerEvents::BoxNone)
        })
        .when(!mobile, |v| v.top(px(8.0)).right(px(12.0)))
        .child(card)
}

fn files_drawer(st: AppState, tab: SessionTab, mobile: bool) -> impl IntoElement {
    let app_owner = st.app_owner;
    let dark = st.dark_mode;
    let lang = st.language;

    let st_drop = st.clone();
    let t_drop = tab.clone();
    let t_hdr = tab.clone();
    let t_path = tab.clone();
    let t_ul_file = tab.clone();
    let st_ul_file = st.clone();
    let t_ul_dir = tab.clone();
    let st_ul_dir = st.clone();
    let st_mkdir = st.clone();
    let st_mkdir2 = st.clone();
    let t_mkdir = tab.clone();
    let t_mkdir2 = tab.clone();
    let t_mkdir_cond = tab.clone();
    let t_rn_cond = tab.clone();
    let st_rn_bar = st.clone();
    let t_rn_bar = tab.clone();
    let t_entries = tab.clone();
    let t_xfers = tab.clone();

    view()
        .w(if mobile {
            DefiniteLength::Fraction(Percentage(0.88))
        } else {
            px(380.0).into()
        })
        .h_full()
        .pb(move || {
            if mobile {
                keyboard_height()
            } else {
                px(0.0)
            }
        })
        .bg(move || Palette::for_dark(dark.get()).surface)
        .border_l_1()
        .border_color(move || Palette::for_dark(dark.get()).border)
        .shadow_xl()
        .on_file_drop(move |ev: &FileDropEvent| {
            handle_file_drop(&st_drop, &t_drop, &ev.uris, false);
        })
        // Drawer header
        .child(dynamic(move || {
            let pal = Palette::for_dark(dark.get());
            let tr = crate::i18n::Tr(lang.get());
            let conflict = t_hdr.conflict_policy.get();
            let t_conflict = t_hdr.clone();
            let t_close = t_hdr.clone();
            let conflict_label = match conflict {
                FileConflictPolicy::Rename => tr.pick("冲突:重命名", "Conflict:Rename"),
                FileConflictPolicy::Overwrite => tr.pick("冲突:覆盖", "Conflict:Overwrite"),
                FileConflictPolicy::Skip => tr.pick("冲突:跳过", "Conflict:Skip"),
            };
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(12.0))
                .when(mobile, |v| v.pt_safe_area_plus(px(10.0)).pb(px(10.0)))
                .when(!mobile, |v| v.py(px(10.0)))
                .border_b_1()
                .border_color(pal.border)
                .child(
                    text(tr.remote_files_title())
                        .text_size(px(14.0))
                        .font_weight(WEIGHT_HEADING)
                        .text_color(pal.fg),
                )
                .child(
                    view()
                        .flex_row()
                        .gap_1()
                        .child(action_btn(
                            conflict_label,
                            pal.surface_alt,
                            pal.muted,
                            Some(pal.border),
                            move || {
                                let next = match t_conflict.conflict_policy.get_untracked() {
                                    FileConflictPolicy::Rename => FileConflictPolicy::Overwrite,
                                    FileConflictPolicy::Overwrite => FileConflictPolicy::Skip,
                                    FileConflictPolicy::Skip => FileConflictPolicy::Rename,
                                };
                                t_conflict.conflict_policy.set(next);
                            },
                        ))
                        .child(icon_btn(
                            Icon::Close,
                            15.0,
                            pal.fg,
                            pal.hover_surface,
                            Some(tr.close()),
                            move || close_files_drawer(&t_close),
                        )),
                )
        }))
        // Path & upload controls (mkdir input statically mounted so progress ticks never drop focus!)
        .child(
            view()
                .p(px(10.0))
                .gap_2()
                .border_b_1()
                .border_color(move || Palette::for_dark(dark.get()).border)
                .child(dynamic(move || {
                    let pal = Palette::for_dark(dark.get());
                    let tr = crate::i18n::Tr(lang.get());
                    let cur_path = t_path.remote_path.get();
                    let parent = t_path.remote_parent.get();
                    let t_up = t_path.clone();
                    let t_ref = t_path.clone();
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .children(parent.map(|p| {
                            action_btn("↑", pal.surface_alt, pal.fg, Some(pal.border), move || {
                                t_up.files_loading.set(true);
                                t_up.handle.list_files(p.clone());
                            })
                        }))
                        .child(
                            text(if cur_path.is_empty() {
                                "/".to_string()
                            } else if cur_path == relaydesk_core::file_transfer::WINDOWS_DRIVES_VIRTUAL_PATH {
                                tr.pick("驱动器列表", "Drives").to_string()
                            } else {
                                cur_path
                            })
                            .flex_1()
                            .text_size(px(12.0))
                            .text_color(pal.muted),
                        )
                        .child(action_btn(
                            tr.refresh(),
                            pal.surface_alt,
                            pal.fg,
                            Some(pal.border),
                            move || {
                                t_ref.files_loading.set(true);
                                t_ref.handle.list_files(t_ref.remote_path.get_untracked());
                            },
                        ))
                }))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap_1()
                        .child(action_btn(
                            move || crate::i18n::Tr(lang.get()).upload_files(),
                            move || Palette::for_dark(dark.get()).primary,
                            rgb(0xffffff),
                            None,
                            move || {
                                let t = t_ul_file.clone();
                                let st_u = st_ul_file.clone();
                                app_owner.run(|| {
                                    spawn(async move {
                                        let tr = crate::i18n::Tr(st_u.language.get_untracked());
                                        if let Err(err) =
                                            validate_upload_dest(&t.remote_path.get_untracked())
                                        {
                                            toast_upload_dest_error(&st_u, &t, err);
                                            return;
                                        }
                                        if t.closing.load(std::sync::atomic::Ordering::Acquire)
                                            || !t.connected.get_untracked()
                                            || t.disconnected.get_untracked().is_some()
                                        {
                                            st_u.show_toast(tr.pick(
                                                "连接已断开，无法上传文件",
                                                "Disconnected; cannot upload files",
                                            ));
                                            return;
                                        }
                                        let pol = t.conflict_policy.get_untracked();
                                        if is_mobile() {
                                            let picked = pick_files(
                                                nsh_core::picker::FilePickRequest::default(),
                                            )
                                            .await;
                                            if let Err(err) =
                                                validate_upload_dest(&t.remote_path.get_untracked())
                                            {
                                                toast_upload_dest_error(&st_u, &t, err);
                                                return;
                                            }
                                            let base_dir = picked_upload_base_dir();
                                            for f in picked {
                                                let tr = crate::i18n::Tr(
                                                    st_u.language.get_untracked(),
                                                );
                                                match validate_picked_file_status(&f) {
                                                    Ok(()) => {}
                                                    Err(PickedUploadError::TooLarge {
                                                        name,
                                                        len,
                                                    }) => {
                                                        st_u.show_toast(if tr.is_zh() {
                                                            format!(
                                                                "文件过大，无法读取：{name} ({})",
                                                                format_file_size(len)
                                                            )
                                                        } else {
                                                            format!(
                                                                "File too large to read: {name} ({})",
                                                                format_file_size(len)
                                                            )
                                                        });
                                                        continue;
                                                    }
                                                    Err(PickedUploadError::WriteFailed(err)) => {
                                                        st_u.show_toast(err);
                                                        continue;
                                                    }
                                                }
                                                let raw_name = f.name.clone();
                                                let data = f.data.clone();
                                                let base = base_dir.clone();
                                                let write_res = tokio::task::spawn_blocking(
                                                    move || {
                                                        write_picked_file_sync(
                                                            &base,
                                                            &raw_name,
                                                            data.bytes(),
                                                        )
                                                    },
                                                )
                                                .await;
                                                match write_res {
                                                    Ok(Ok((safe_name, path))) => {
                                                        if t.closing.load(std::sync::atomic::Ordering::Acquire)
                                                            || !t.connected.get_untracked()
                                                            || t.disconnected.get_untracked().is_some()
                                                        {
                                                            crate::state::remove_temp_upload_async(
                                                                path,
                                                            );
                                                            continue;
                                                        }
                                                        let cur_dest = match validate_upload_dest(
                                                            &t.remote_path.get_untracked(),
                                                        ) {
                                                            Ok(d) => d,
                                                            Err(err) => {
                                                                crate::state::remove_temp_upload_async(path);
                                                                toast_upload_dest_error(&st_u, &t, err);
                                                                continue;
                                                            }
                                                        };
                                                        let enqueued = t.handle.upload_path(
                                                            path.clone(),
                                                            cur_dest,
                                                            pol,
                                                        );
                                                        t.register_temp_upload_if_enqueued(
                                                            enqueued,
                                                            safe_name.clone(),
                                                            path,
                                                        );
                                                        if !enqueued {
                                                            st_u.show_toast(if tr.is_zh() {
                                                                format!(
                                                                    "上传队列已满或连接已断开：{safe_name}"
                                                                )
                                                            } else {
                                                                format!(
                                                                    "Upload queue full or disconnected: {safe_name}"
                                                                )
                                                            });
                                                        }
                                                    }
                                                    Ok(Err(e)) => {
                                                        st_u.show_toast(if tr.is_zh() {
                                                            format!("暂存上传文件失败：{e}")
                                                        } else {
                                                            format!("Failed to stage upload: {e}")
                                                        });
                                                    }
                                                    Err(e) => {
                                                        st_u.show_toast(if tr.is_zh() {
                                                            format!("暂存上传任务异常：{e}")
                                                        } else {
                                                            format!(
                                                                "Upload staging task failed: {e}"
                                                            )
                                                        });
                                                    }
                                                }
                                            }
                                        } else if let Ok(paths) = file_dialog().open_files().await {
                                            let dest = match validate_upload_dest(
                                                &t.remote_path.get_untracked(),
                                            ) {
                                                Ok(d) => d,
                                                Err(err) => {
                                                    toast_upload_dest_error(&st_u, &t, err);
                                                    return;
                                                }
                                            };
                                            if t.closing.load(std::sync::atomic::Ordering::Acquire)
                                                || !t.connected.get_untracked()
                                                || t.disconnected.get_untracked().is_some()
                                            {
                                                return;
                                            }
                                            for p in paths {
                                                t.handle.upload_path(p, dest.clone(), pol);
                                            }
                                        }
                                    });
                                });
                            },
                        ))
                        .children((!mobile).then(|| {
                            action_btn(
                                move || crate::i18n::Tr(lang.get()).upload_folder(),
                                move || Palette::for_dark(dark.get()).surface_alt,
                                move || Palette::for_dark(dark.get()).fg,
                                None,
                                move || {
                                    let t = t_ul_dir.clone();
                                    let st_u = st_ul_dir.clone();
                                    app_owner.run(|| {
                                        spawn(async move {
                                            if let Err(err) =
                                                validate_upload_dest(&t.remote_path.get_untracked())
                                            {
                                                toast_upload_dest_error(&st_u, &t, err);
                                                return;
                                            }
                                            let pol = t.conflict_policy.get_untracked();
                                            if let Ok(Some(dir)) =
                                                file_dialog().open_folder().await
                                            {
                                                let dest = match validate_upload_dest(
                                                    &t.remote_path.get_untracked(),
                                                ) {
                                                    Ok(d) => d,
                                                    Err(err) => {
                                                        toast_upload_dest_error(&st_u, &t, err);
                                                        return;
                                                    }
                                                };
                                                if t.closing.load(std::sync::atomic::Ordering::Acquire)
                                                    || !t.connected.get_untracked()
                                                    || t.disconnected.get_untracked().is_some()
                                                {
                                                    return;
                                                }
                                                t.handle.upload_path(dir, dest, pol);
                                            }
                                        });
                                    });
                                },
                            )
                        })),
                )
                .child(when(
                    move || {
                        t_mkdir_cond.remote_path.get()
                            != relaydesk_core::file_transfer::WINDOWS_DRIVES_VIRTUAL_PATH
                    },
                    move || {
                        let s_mk1 = st_mkdir.clone();
                        let s_mk2 = st_mkdir2.clone();
                        let t_mk1 = t_mkdir.clone();
                        let t_mk2 = t_mkdir2.clone();
                        let mk_sig = tab.mkdir_text;
                        let mk_esc = tab.mkdir_text;
                        view()
                            .flex_row()
                            .gap_1()
                            .child(
                                styled_input(
                                    mk_sig,
                                    move || {
                                        crate::i18n::Tr(lang.get())
                                            .new_folder_placeholder()
                                            .to_string()
                                    },
                                    false,
                                    dark,
                                )
                                .flex_1()
                                .on_key_press(move |k: &str| {
                                    if k == "Escape" {
                                        mk_esc.set(String::new());
                                    }
                                })
                                .on_submit(move |_: &str| do_mkdir(&s_mk1, &t_mk1)),
                            )
                            .child(action_btn(
                                move || crate::i18n::Tr(lang.get()).create_folder(),
                                move || Palette::for_dark(dark.get()).surface_alt,
                                move || Palette::for_dark(dark.get()).fg,
                                None,
                                move || do_mkdir(&s_mk2, &t_mk2),
                            ))
                    },
                ))
                // Cross-platform inline rename bar (works identically on Linux GTK, Windows, and
                // Android — avoids `alert_dialog().input()` which Linux GTK does not render!).
                .child(when(
                    move || t_rn_cond.renaming_path.get().is_some(),
                    move || {
                        let s_sub = st_rn_bar.clone();
                        let s_ok = st_rn_bar.clone();
                        let t_sub = t_rn_bar.clone();
                        let t_ok = t_rn_bar.clone();
                        let t_cancel = t_rn_bar.clone();
                        let t_esc = t_rn_bar.clone();
                        let rn_sig = t_rn_bar.rename_text;
                        view()
                            .p(px(8.0))
                            .rounded(px(8.0))
                            .bg(move || Palette::for_dark(dark.get()).badge_bg)
                            .border_1()
                            .border_color(move || Palette::for_dark(dark.get()).primary)
                            .gap_1()
                            .child(
                                text(move || crate::i18n::Tr(lang.get()).rename())
                                    .text_size(px(11.5))
                                    .font_weight(WEIGHT_HEADING)
                                    .text_color(move || Palette::for_dark(dark.get()).primary),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .gap_1()
                                    .child(
                                        styled_input(
                                            rn_sig,
                                            move || {
                                                crate::i18n::Tr(lang.get()).rename().to_string()
                                            },
                                            false,
                                            dark,
                                        )
                                        .auto_focus(true)
                                        .select_text_on_focus(true)
                                        .flex_1()
                                        .on_key_press(move |k: &str| {
                                            if k == "Escape" {
                                                t_esc.renaming_path.set(None);
                                                t_esc.rename_text.set(String::new());
                                            }
                                        })
                                        .on_submit(move |_: &str| do_rename(&s_sub, &t_sub)),
                                    )
                                    .child(action_btn(
                                        move || crate::i18n::Tr(lang.get()).pick("确定", "OK"),
                                        move || Palette::for_dark(dark.get()).primary,
                                        rgb(0xffffff),
                                        None,
                                        move || do_rename(&s_ok, &t_ok),
                                    ))
                                    .child(action_btn(
                                        move || crate::i18n::Tr(lang.get()).cancel(),
                                        move || Palette::for_dark(dark.get()).surface_alt,
                                        move || Palette::for_dark(dark.get()).fg,
                                        None,
                                        move || {
                                            t_cancel.renaming_path.set(None);
                                            t_cancel.rename_text.set(String::new());
                                        },
                                    )),
                            )
                    },
                )),
        )
        // Remote file list (uses native OS alert dialogs for Rename & Delete confirmation!)
        .child(
            scroll().flex_1().child(dynamic(move || {
                let pal = Palette::for_dark(dark.get());
                let tr = crate::i18n::Tr(lang.get());
                let cur_path_for_entries = t_entries.remote_path.get();
                let entries = t_entries.remote_entries.get();
                let loading = t_entries.files_loading.get();
                let err = t_entries.files_error.get();

                view()
                    .p(px(8.0))
                    .when(mobile, |v| v.pb_safe_area_plus(px(12.0)))
                    .gap_1()
                    .children(err.map(|e| text(e).text_size(px(12.0)).text_color(pal.danger)))
                    .children(loading.then(|| {
                        text(tr.loading())
                            .text_size(px(12.5))
                            .text_color(pal.muted)
                    }))
                    .children((!loading && entries.is_empty()).then(|| {
                        text(tr.empty_folder())
                            .text_size(px(12.5))
                            .text_color(pal.muted)
                    }))
                    .children(entries.into_iter().map(|entry| {
                        let t_open = t_entries.clone();
                        let t_dl = t_entries.clone();
                        let t_rn = t_entries.clone();
                        let t_del = t_entries.clone();
                        let is_drive_entry = cur_path_for_entries
                            == relaydesk_core::file_transfer::WINDOWS_DRIVES_VIRTUAL_PATH
                            || relaydesk_core::file_transfer::is_windows_drive_root_or_virtual(
                                &entry.path,
                            );

                        let ep = entry.path.clone();
                        let ep_dl = entry.path.clone();
                        let ep_rn = entry.path.clone();
                        let ep_del = entry.path.clone();
                        let ename = entry.name.clone();
                        let ename_rn = entry.name.clone();
                        let ename_del = entry.name.clone();
                        let is_dir = entry.is_dir;
                        let size_label = (!is_dir).then(|| format_file_size(entry.size));

                        let name_row = view()
                            .flex_1()
                            .min_w(px(0.0))
                            .overflow_hidden()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .when(is_dir, |v| v.cursor(Cursor::Pointer))
                            .on_press(move |_: &PressEvent| {
                                if is_dir {
                                    t_open.files_loading.set(true);
                                    t_open.handle.list_files(ep.clone());
                                }
                            })
                            .child(icon_view(
                                if is_dir { Icon::Folder } else { Icon::File },
                                15.0,
                                if is_dir {
                                    rgb(0xf59e0b)
                                } else {
                                    pal.muted
                                },
                            ))
                            .child(
                                text(ename)
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .text_size(px(12.5))
                                    .text_color(pal.fg),
                            )
                            .children(size_label.map(|sz| {
                                text(sz).text_size(px(11.0)).text_color(pal.muted)
                            }));

                        let actions_row = view()
                            .flex_row()
                            .flex_shrink(0.0)
                            .gap_1()
                            .child(action_btn(
                                tr.download(),
                                pal.surface,
                                pal.fg,
                                Some(pal.border),
                                move || {
                                    let dst = t_dl.local_download_dir.get_untracked();
                                    let pol = t_dl.conflict_policy.get_untracked();
                                    t_dl.handle.download_path(ep_dl.clone(), dst, pol);
                                },
                            ))
                            .child(action_btn(
                                tr.rename(),
                                pal.surface,
                                pal.muted,
                                Some(pal.border),
                                move || {
                                    t_rn.renaming_path.set(Some(ep_rn.clone()));
                                    t_rn.rename_text.set(ename_rn.clone());
                                },
                            ))
                            .child(action_btn(
                                tr.delete(),
                                pal.danger_bg,
                                pal.danger,
                                None,
                                move || {
                                    let t = t_del.clone();
                                    let target_path = ep_del.clone();
                                    let answer = alert_dialog()
                                        .title(tr.confirm_delete())
                                        .description(ename_del.clone())
                                        .cancel("cancel", tr.cancel())
                                        .destructive("delete", tr.delete())
                                        .show();
                                    app_owner.run(|| {
                                        spawn(async move {
                                            if answer.await.is_ok_and(|r| {
                                                r.action.as_deref() == Some("delete")
                                            }) {
                                                // Host replies to `FileDeleteRequest` with a fresh
                                                // `FileListResponse` (including any error); do NOT
                                                // follow up with a redundant `list_files` that would
                                                // overwrite error feedback.
                                                t.files_loading.set(true);
                                                t.handle.delete_remote(target_path);
                                            }
                                        });
                                    });
                                },
                            ));

                        view()
                            .p(px(8.0))
                            .rounded(px(8.0))
                            .bg(pal.surface_alt)
                            .hover(move |s| s.bg(pal.hover_surface))
                            .when(mobile, |v| v.gap(px(6.0)))
                            .when(!mobile, |v| {
                                v.flex_row().items_center().justify_between().gap_2()
                            })
                            .child(name_row)
                            .children((!is_drive_entry).then_some(actions_row))
                    }))
            })),
        )
        // Transfers queue footer (isolated so progress updates never disturb file list or inputs)
        .child(dynamic(move || {
            let pal = Palette::for_dark(dark.get());
            let tr = crate::i18n::Tr(lang.get());
            let transfers = t_xfers.transfers.get();
            (!transfers.is_empty()).then(|| {
                view()
                    .max_h(px(150.0))
                    .p(px(10.0))
                    .when(mobile, |v| v.pb_safe_area_plus(px(10.0)))
                    .border_t_1()
                    .border_color(pal.border)
                    .gap_1()
                    .child(
                        text(tr.transfers_title())
                            .text_size(px(11.5))
                            .font_weight(WEIGHT_HEADING)
                            .text_color(pal.muted),
                    )
                    .child(
                        scroll().flex_1().child(
                            view().gap_1().children(transfers.into_iter().map(|xf| {
                                let pct_val = if xf.total_bytes > 0 {
                                    ((xf.done_bytes as f64 / xf.total_bytes as f64) * 100.0)
                                        .clamp(0.0, 100.0) as u32
                                } else {
                                    100
                                };
                                let status = match &xf.finished {
                                    Some((true, _)) => tr.transfer_done().to_string(),
                                    Some((false, err)) => format!("{}: {err}", tr.transfer_failed()),
                                    None => format!("{pct_val}%"),
                                };
                                let arrow = if xf.is_upload { "↑" } else { "↓" };
                                let is_active = xf.finished.is_none();
                                let xf_id = xf.id;
                                let t_cancel_xf = t_xfers.clone();
                                view()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        text(format!("{arrow} {}", xf.name))
                                            .flex_1()
                                            .text_size(px(11.5))
                                            .text_color(pal.fg),
                                    )
                                    .child(
                                        text(status)
                                            .text_size(px(11.0))
                                            .text_color(match xf.finished {
                                                Some((true, _)) => pal.success,
                                                Some((false, _)) => pal.danger,
                                                None => pal.primary,
                                            }),
                                    )
                                    .children(is_active.then(|| {
                                        icon_btn(
                                            Icon::Close,
                                            11.0,
                                            pal.muted,
                                            pal.danger_bg,
                                            Some(tr.cancel()),
                                            move || t_cancel_xf.handle.cancel_transfer(xf_id),
                                        )
                                        .size(px(20.0))
                                    }))
                            })),
                        ),
                    )
            })
        }))
}

fn popover_header(
    title: &'static str,
    pal: Palette,
    on_close: impl Fn() + 'static,
) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            text(title)
                .text_size(px(13.5))
                .font_weight(WEIGHT_HEADING)
                .text_color(pal.fg),
        )
        .child(icon_btn(
            Icon::Close,
            14.0,
            pal.muted,
            pal.hover_surface,
            None,
            on_close,
        ))
}

/// Validate a single remote file/folder name segment for mkdir and rename operations.
fn validate_remote_entry_name(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty");
    }
    if trimmed == "." || trimmed == ".." || trimmed.contains(['/', '\\', '\0']) {
        return Err("invalid");
    }
    Ok(trimmed.to_string())
}

fn do_mkdir(st: &AppState, tab: &SessionTab) {
    let raw = tab.mkdir_text.get_untracked();
    if raw.trim().is_empty() {
        return;
    }
    let tr = crate::i18n::Tr(st.language.get_untracked());
    let name = match validate_remote_entry_name(&raw) {
        Ok(n) => n,
        Err(_) => {
            st.show_toast(tr.pick(
                "文件夹名称无效（不能包含 / \\ 或为 . / ..）",
                "Invalid folder name (cannot contain / \\ or be . / ..)",
            ));
            return;
        }
    };
    let cur = tab.remote_path.get_untracked();
    let Some(full) = build_mkdir_target_path(&cur, &name) else {
        return;
    };
    tab.files_loading.set(true);
    tab.handle.mkdir(full);
    tab.mkdir_text.set(String::new());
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

fn handle_file_drop(st: &AppState, tab: &SessionTab, uris: &[String], from_canvas: bool) {
    let dest = match validate_upload_dest(&tab.remote_path.get_untracked()) {
        Ok(d) => d,
        Err(err) => {
            if matches!(err, UploadDestError::Empty) && from_canvas {
                tab.show_files.set(true);
            }
            toast_upload_dest_error(st, tab, err);
            return;
        }
    };
    let tr = crate::i18n::Tr(st.language.get_untracked());
    let conflict = tab.conflict_policy.get_untracked();
    let mut uploaded = 0usize;
    for uri in uris {
        if let Some(path) = file_uri_to_path(uri) {
            if tab.handle.upload_path(path, dest.clone(), conflict) {
                uploaded += 1;
            }
        }
    }
    if uploaded > 0 {
        if from_canvas {
            tab.show_files.set(true);
        }
        tab.notice.set(Some(if tr.is_zh() {
            format!("开始上传 {uploaded} 个拖拽文件/目录...")
        } else {
            format!("Uploading {uploaded} dropped item(s)...")
        }));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UploadDestError {
    VirtualDrives,
    Empty,
}

fn validate_upload_dest(dest: &str) -> Result<String, UploadDestError> {
    let trimmed = dest.trim();
    if trimmed.is_empty() {
        return Err(UploadDestError::Empty);
    }
    if trimmed == relaydesk_core::file_transfer::WINDOWS_DRIVES_VIRTUAL_PATH {
        return Err(UploadDestError::VirtualDrives);
    }
    Ok(dest.to_string())
}

fn toast_upload_dest_error(st: &AppState, tab: &SessionTab, err: UploadDestError) {
    let tr = crate::i18n::Tr(st.language.get_untracked());
    match err {
        UploadDestError::VirtualDrives => {
            st.show_toast(tr.pick(
                "不能直接上传到驱动器列表，请先进入某个磁盘目录",
                "Cannot upload to Drives list; open a drive folder first",
            ));
        }
        UploadDestError::Empty => {
            tab.files_loading.set(true);
            tab.handle.list_files(String::new());
            st.show_toast(tr.pick(
                "请先在远端文件面板选择目标目录后再上传",
                "Please choose a remote folder in Files before uploading",
            ));
        }
    }
}

fn build_mkdir_target_path(cur: &str, name: &str) -> Option<String> {
    let trimmed = cur.trim();
    if trimmed.is_empty()
        || trimmed == relaydesk_core::file_transfer::WINDOWS_DRIVES_VIRTUAL_PATH
    {
        return None;
    }
    let full = join_remote_child(trimmed, name);
    if relaydesk_core::file_transfer::is_windows_drive_root_or_virtual(&full) {
        return None;
    }
    Some(full)
}

fn do_rename(st: &AppState, tab: &SessionTab) {
    let Some(old_path) = tab.renaming_path.get_untracked() else {
        return;
    };
    let raw = tab.rename_text.get_untracked();
    let tr = crate::i18n::Tr(st.language.get_untracked());
    let new_name = match validate_remote_entry_name(&raw) {
        Ok(n) => n,
        Err(_) => {
            st.show_toast(tr.pick(
                "名称无效（不能为空、不能包含 / \\ 或为 . / ..）",
                "Invalid name (cannot be empty, contain / \\, or be . / ..)",
            ));
            return;
        }
    };
    tab.renaming_path.set(None);
    tab.rename_text.set(String::new());
    if relaydesk_core::file_transfer::is_windows_drive_root_or_virtual(&old_path) {
        return;
    }
    let new_path = join_remote_sibling(&old_path, &new_name);
    if new_path != old_path {
        tab.files_loading.set(true);
        tab.handle.rename_remote(old_path, new_path);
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

fn format_file_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn join_remote_child(base: &str, child: &str) -> String {
    let sep = if base.contains('\\') { '\\' } else { '/' };
    if base.is_empty() || base == "/" {
        format!("/{child}")
    } else if base.ends_with('/') || base.ends_with('\\') {
        format!("{base}{child}")
    } else {
        format!("{base}{sep}{child}")
    }
}

fn join_remote_sibling(old_path: &str, new_name: &str) -> String {
    if let Some((parent, _)) = old_path.rsplit_once(['/', '\\']) {
        let sep = if old_path.contains('\\') { '\\' } else { '/' };
        if parent.is_empty() {
            format!("/{new_name}")
        } else {
            format!("{parent}{sep}{new_name}")
        }
    } else {
        new_name.to_string()
    }
}

fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    if let Ok(parsed) = url::Url::parse(uri) {
        if parsed.scheme() == "file" {
            return parsed.to_file_path().ok();
        }
    }
    let p = PathBuf::from(uri);
    p.exists().then_some(p)
}

static UPLOAD_STAGE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Debug, PartialEq, Eq)]
enum PickedUploadError {
    TooLarge { name: String, len: u64 },
    WriteFailed(String),
}

fn validate_picked_file_status(f: &nsh_core::picker::PickedFile) -> Result<(), PickedUploadError> {
    match f.status {
        nsh_core::picker::PickedStatus::Read => Ok(()),
        nsh_core::picker::PickedStatus::TooLarge => Err(PickedUploadError::TooLarge {
            name: f.name.clone(),
            len: f.len,
        }),
        _ => Err(PickedUploadError::WriteFailed(format!(
            "unreadable picked file: {}",
            f.name
        ))),
    }
}

fn picked_upload_base_dir() -> PathBuf {
    crate::state::picked_upload_base_dir()
}

fn sanitize_upload_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == '\0' {
                '_'
            } else {
                c
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "upload.bin".to_string()
    } else {
        cleaned
    }
}

fn write_picked_file_sync(
    base_dir: &std::path::Path,
    raw_name: &str,
    bytes: &[u8],
) -> std::io::Result<(String, PathBuf)> {
    let seq = UPLOAD_STAGE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let subdir = base_dir.join(format!("{}-{nanos}-{seq}", std::process::id()));
    std::fs::create_dir_all(&subdir)?;
    let safe_name = sanitize_upload_filename(raw_name);
    let path = subdir.join(&safe_name);
    if let Err(err) = std::fs::write(&path, bytes) {
        let _ = std::fs::remove_dir_all(&subdir);
        return Err(err);
    }
    Ok((safe_name, path))
}

fn kv_row(label: &'static str, val: String, pal: Palette) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .child(text(label).text_size(px(12.0)).text_color(pal.muted))
        .child(
            text(val)
                .text_size(px(12.0))
                .font_weight(WEIGHT_REGULAR)
                .text_color(pal.fg),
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
        st.on_key_up(UnifiedKeyCode::KeyZ, &mut out);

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
    fn picked_file_status_rejects_too_large_and_stages_then_cleans_up() {
        let too_large = nsh_core::picker::PickedFile::too_large(
            "huge.iso",
            "application/octet-stream",
            4 * 1024 * 1024 * 1024,
        );
        assert_eq!(
            validate_picked_file_status(&too_large),
            Err(PickedUploadError::TooLarge {
                name: "huge.iso".to_string(),
                len: 4 * 1024 * 1024 * 1024,
            })
        );

        let ok_file = nsh_core::picker::PickedFile::new(
            "report.txt",
            "text/plain",
            nsh_core::image::ImageData::new(b"hello".to_vec()),
        );
        assert_eq!(validate_picked_file_status(&ok_file), Ok(()));

        let base = std::env::temp_dir()
            .join(format!("relaydesk-ui-stage-test-{}", std::process::id()))
            .join("relaydesk-upload");
        let _ = std::fs::remove_dir_all(base.parent().unwrap());

        let (name1, path1) = write_picked_file_sync(&base, "dir/dup.txt", b"first").unwrap();
        let (name2, path2) = write_picked_file_sync(&base, "dir/dup.txt", b"second").unwrap();
        assert_eq!(name1, "dir_dup.txt");
        assert_eq!(name2, "dir_dup.txt");
        assert_ne!(path1, path2, "concurrent same-name uploads must not collide");
        assert_eq!(std::fs::read(&path1).unwrap(), b"first");
        assert_eq!(std::fs::read(&path2).unwrap(), b"second");

        let sub1 = path1.parent().unwrap().to_path_buf();
        crate::state::remove_temp_upload(&path1);
        assert!(!path1.exists());
        assert!(!sub1.exists());
        assert!(path2.exists(), "cleaning upload 1 must not touch upload 2");

        crate::state::remove_temp_upload(&path2);
        assert!(!path2.exists());
        let _ = std::fs::remove_dir_all(base.parent().unwrap());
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
    fn validate_remote_entry_name_rejects_traversal_and_separators() {
        assert_eq!(validate_remote_entry_name("  report.pdf  "), Ok("report.pdf".into()));
        for bad in ["", "   ", ".", "..", "a/b", r"a\b", "a\0b"] {
            assert!(
                validate_remote_entry_name(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn build_mkdir_target_path_allows_drive_root_parent_and_rejects_virtual() {
        assert_eq!(build_mkdir_target_path("", "NewFolder"), None);
        assert_eq!(build_mkdir_target_path("__drives__", "NewFolder"), None);
        assert_eq!(
            build_mkdir_target_path(r"C:\", "NewFolder"),
            Some(r"C:\NewFolder".to_string())
        );
        assert_eq!(
            build_mkdir_target_path("D:/", "Projects"),
            Some("D:/Projects".to_string())
        );
        assert_eq!(
            build_mkdir_target_path("/tmp", "sub"),
            Some("/tmp/sub".to_string())
        );
    }

    #[test]
    fn validate_upload_dest_rejects_empty_and_virtual_drives() {
        assert_eq!(validate_upload_dest(""), Err(UploadDestError::Empty));
        assert_eq!(validate_upload_dest("   "), Err(UploadDestError::Empty));
        assert_eq!(
            validate_upload_dest(relaydesk_core::file_transfer::WINDOWS_DRIVES_VIRTUAL_PATH),
            Err(UploadDestError::VirtualDrives)
        );
        assert_eq!(
            validate_upload_dest(r"C:\Users\demo"),
            Ok(r"C:\Users\demo".to_string())
        );
        assert_eq!(validate_upload_dest("/tmp"), Ok("/tmp".to_string()));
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
