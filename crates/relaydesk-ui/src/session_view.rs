use crate::icons::{Icon, icon_view};
use crate::keymap::map_key_event_for_platform;
use crate::state::{AppState, SessionTab, TerminalMode, TouchControlMode};
use crate::theme::{Palette, action_btn, icon_btn, is_mobile, styled_input, tip, toolbar_btn};
use crate::video_renderer::{
    RemoteVideoRenderer, ScaleMode, VideoViewportRect, choose_best_resolution,
};
use nsh_base::{AlertDialogInput, TerminalEvent, alert_dialog};
use nsh_core::{
    TouchEvent, TouchPhase,
    desktop::WindowMode,
    element::desktop::current_window,
    geometry::Percentage,
    prelude::*,
};
use nsh_gpu::GpuViewExt;
use relaydesk_proto::{
    ControlMsg, FileConflictPolicy, MouseButton as ProtoMouseButton, UnifiedKeyCode,
};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

/// Tracks desktop mouse button down/up state across NSH pointer events so ALL buttons
/// (Left, Right, Middle, Back, Forward) support both single clicks AND hold-and-drag:
/// - Left: `on_press_down` -> `on_mouse_move` -> `on_mouse_up(Left)`
/// - Right: `on_context_menu` (fires on press-down on Windows & Linux) -> `on_mouse_move` -> `on_mouse_up(Right)`
/// - Middle/Back/Forward: first `on_mouse_move` with `pressed_button` emits `down: true` for smooth
///   hold-and-drag; stationary click without move emits `down: true` + `down: false` on `on_mouse_up`.
#[derive(Default)]
struct DesktopMouseState {
    held_mask: u8,
}

impl DesktopMouseState {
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
        out.push(ControlMsg::MouseMove { x_norm: nx, y_norm: ny });
        if !self.is_down(ProtoMouseButton::Right) {
            self.set_down(ProtoMouseButton::Right, true);
            out.push(ControlMsg::MouseButton {
                button: ProtoMouseButton::Right,
                down: true,
            });
        }
    }

    fn on_move(
        &mut self,
        nx: f32,
        ny: f32,
        pressed: Option<MouseButton>,
        out: &mut Vec<ControlMsg>,
    ) {
        out.push(ControlMsg::MouseMove { x_norm: nx, y_norm: ny });
        if let Some(btn) = pressed.map(Self::to_proto) {
            // Middle/Back/Forward (and Right fallback when no context_menu fired) start dragging
            // on the very first move pixel while held down.
            if btn != ProtoMouseButton::Left && !self.is_down(btn) {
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
        out.push(ControlMsg::MouseMove { x_norm: nx, y_norm: ny });
        if self.is_down(btn) {
            self.set_down(btn, false);
            out.push(ControlMsg::MouseButton {
                button: btn,
                down: false,
            });
        } else if btn != ProtoMouseButton::Left {
            // Stationary Middle / Back / Forward click (released without moving 1px).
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
}

/// Active touch gesture tracker for Android / touchscreen remote control:
/// - 1 finger tap -> left click
/// - 1 finger drag -> direct drag or relative trackpad cursor move
/// - 2 fingers drag -> remote mouse wheel scroll
/// - 2 fingers pinch -> local video zoom & pan
#[derive(Default)]
struct TouchTracker {
    active_count: usize,
    start_pos: (f32, f32),
    last_pos: (f32, f32),
    moved: bool,
    was_multi: bool,
    last_pinch_dist: f32,
    last_two_center: (f32, f32),
    virtual_cursor: (f32, f32),
}

/// Complete remote session view (Desktop & Android responsive).
/// Uses fine-grained NSH reactivity so `gpu_view()` (`RemoteVideoRenderer`) and
/// `nsh_base::terminal()` stay mounted across 1s FPS/RTT ticks, toasts, drawers, and popovers.
pub fn session_view(st: AppState, tab: SessionTab) -> impl IntoElement {
    let win = current_window();
    let mobile = is_mobile();
    let dark = st.dark_mode;

    let st_tb = st.clone();
    let t_tb = tab.clone();
    let t_tb_cond = tab.clone();
    let win_tb = win.clone();

    let st_sc = st.clone();
    let t_sc = tab.clone();
    let t_sc_cond = tab.clone();

    let st_ime = st.clone();
    let t_ime = tab.clone();
    let t_ime_cond = tab.clone();

    let st_rec = st.clone();
    let t_rec = tab.clone();

    let t_notice = tab.clone();

    let st_vid = st.clone();
    let t_vid = tab.clone();
    let t_vid_cond = tab.clone();

    let st_term = st.clone();
    let t_term = tab.clone();
    let t_term_cond = tab.clone();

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

    let st_mkeys = st.clone();
    let t_mkeys = tab.clone();
    let t_mkeys_cond = tab.clone();

    view()
        .flex_1()
        .bg(move || Palette::for_dark(dark.get()).canvas_bg)
        // 1. Top remote toolbar (re-renders independently on FPS/RTT ticks)
        .child(when(
            move || !t_tb_cond.toolbar_collapsed.get(),
            move || {
                let s = st_tb.clone();
                let t = t_tb.clone();
                let w = win_tb.clone();
                dynamic(move || {
                    let pal = Palette::for_dark(s.dark_mode.get());
                    if mobile {
                        mobile_toolbar(s.clone(), t.clone(), pal).into_element()
                    } else {
                        desktop_toolbar(s.clone(), t.clone(), w.clone(), pal).into_element()
                    }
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
        // 3. Mobile soft keyboard IME bar (statically mounted while open so input never loses focus)
        .child(when(
            move || mobile && t_ime_cond.show_mobile_ime.get(),
            move || mobile_ime_bar(st_ime.clone(), t_ime.clone()),
        ))
        // 4. Reconnecting banner
        .child(dynamic(move || {
            let tr = st_rec.tr();
            let t = t_rec.clone();
            t_rec.reconnecting.get().map(|(attempt, delay_secs, reason)| {
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px(px(12.0))
                    .py(px(7.0))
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
            t_notice.notice.get().map(|msg| {
                view()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px(px(12.0))
                    .py(px(6.0))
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
                            .child(icon_view(Icon::Close, 13.0, "#e0f2fe")),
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
                .child(
                    view()
                        .flex_1()
                        .h_full()
                        .relative()
                        // Video surface mounts ONCE per session (hidden only in Full terminal mode)
                        .child(when(
                            move || t_vid_cond.terminal_mode.get() != TerminalMode::Full,
                            move || video_surface(st_vid.clone(), t_vid.clone(), mobile),
                        ))
                        // Native Terminal mounts ONCE while open and preserves buffer across Split <-> Full!
                        .child(when(
                            move || t_term_cond.terminal_mode.get() != TerminalMode::Closed,
                            move || terminal_panel(st_term.clone(), t_term.clone()),
                        ))
                        // Floating expand pill when toolbar is collapsed
                        .child(when(
                            move || t_exp_cond.toolbar_collapsed.get(),
                            move || {
                                let t = t_exp.clone();
                                let lang = st_exp.language;
                                view()
                                    .absolute()
                                    .top(px(10.0))
                                    .left(px(12.0))
                                    .child(toolbar_btn(
                                        move || crate::i18n::Tr(lang.get()).viewer_expand_toolbar(),
                                        false,
                                        false,
                                        move || t.toolbar_collapsed.set(false),
                                    ))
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
                // Connection details popover
                .child(when(
                    move || t_info_cond.show_conn_info.get(),
                    move || {
                        let s = st_info.clone();
                        let t = t_info.clone();
                        dynamic(move || {
                            let pal = Palette::for_dark(s.dark_mode.get());
                            connection_info_popover(t.clone(), s.tr(), pal)
                        })
                    },
                ))
                // Resolution picker popover
                .child(when(
                    move || t_res_cond.show_res_menu.get(),
                    move || {
                        let s = st_res.clone();
                        let t = t_res.clone();
                        dynamic(move || {
                            let pal = Palette::for_dark(s.dark_mode.get());
                            resolution_popover(t.clone(), s.tr(), pal)
                        })
                    },
                ))
                // TCP Tunnels popover (inputs mounted ONCE; rules list updates locally)
                .child(when(
                    move || t_tun_cond.show_tunnels.get(),
                    move || tunnels_popover(st_tun.clone(), t_tun.clone()),
                ))
                // Remote Files Drawer (mkdir input mounted ONCE; entries & transfers update locally)
                .child(when(
                    move || t_files_cond.show_files.get(),
                    move || files_drawer(st_files.clone(), t_files.clone(), mobile),
                )),
        )
        // 7. Android floating virtual shortcut/key bar at bottom
        .child(when(
            move || mobile && t_mkeys_cond.show_mobile_keys.get(),
            move || {
                let s = st_mkeys.clone();
                let t = t_mkeys.clone();
                dynamic(move || mobile_virtual_keys_bar(t.clone(), s.tr()))
            },
        ))
}

fn desktop_toolbar(
    st: AppState,
    tab: SessionTab,
    win: nsh_core::element::desktop::WindowRef,
    pal: Palette,
) -> impl IntoElement {
    let tr = st.tr();
    let title = tab.title.get();
    let rtt = tab.rtt_ms.get();
    let fps = tab.fps.get();
    let connected = tab.connected.get();
    let (rw, rh) = tab.remote_size.get();
    let displays = tab.displays.get();
    let active_disp = tab.active_display.get();
    let preset = tab.quality_preset.get();
    let scale = tab.scale_mode.get();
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
    let t_res = tab.clone();
    let t_qual = tab.clone();
    let t_scale = tab.clone();
    let t_keys = tab.clone();
    let t_term = tab.clone();
    let t_tun = tab.clone();
    let t_files = tab.clone();
    let t_idr = tab.clone();
    let t_full = tab.clone();
    let t_coll = tab.clone();
    let st_disc = st.clone();
    let disc_id = tab.id;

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
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(icon_view(Icon::Monitor, 15.0, "#93c5fd"))
                .child(
                    text(title)
                        .text_size(px(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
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
                }))
                .children((rw > 0 && rh > 0).then(|| {
                    toolbar_btn(
                        format!("{rw}×{rh}"),
                        tab.show_res_menu.get(),
                        false,
                        move || {
                            t_res.show_res_menu.update(|v| *v = !*v);
                            t_res.show_conn_info.set(false);
                            t_res.show_tunnels.set(false);
                        },
                    )
                    .tooltip(tip(tr.tip_resolution()))
                })),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1()
                .child(
                    toolbar_btn(tr.quality_short(preset), false, false, move || {
                        let next = preset.next();
                        t_qual.quality_preset.set(next);
                        t_qual.handle.set_quality_preset(next);
                    })
                    .tooltip(tip(tr.tip_quality())),
                )
                .child(
                    toolbar_btn(
                        match scale {
                            ScaleMode::Fit => tr.viewer_fit(),
                            ScaleMode::Original1to1 => tr.viewer_original(),
                        },
                        scale == ScaleMode::Original1to1,
                        false,
                        move || {
                            let next = match t_scale.scale_mode.get_untracked() {
                                ScaleMode::Fit => ScaleMode::Original1to1,
                                ScaleMode::Original1to1 => ScaleMode::Fit,
                            };
                            t_scale.scale_mode.set(next);
                            t_scale.zoom.set(1.0);
                            t_scale.pan_x.set(0.0);
                            t_scale.pan_y.set(0.0);
                            t_scale.sync_video_transform();
                        },
                    )
                    .tooltip(tip(tr.tip_scale_mode())),
                )
                .child(toolbar_btn(tr.viewer_keys(), shortcuts_open, false, move || {
                    t_keys.show_shortcuts.update(|v| *v = !*v);
                }))
                .child(toolbar_btn(tr.viewer_terminal(), term_open, false, move || {
                    let next = if t_term.terminal_mode.get_untracked() == TerminalMode::Closed {
                        TerminalMode::Split
                    } else {
                        TerminalMode::Closed
                    };
                    t_term.set_terminal_mode(next);
                }))
                .child(toolbar_btn(tr.viewer_tunnels(), tunnels_open, false, move || {
                    t_tun.show_tunnels.update(|v| *v = !*v);
                    t_tun.show_conn_info.set(false);
                    t_tun.show_res_menu.set(false);
                }))
                .child(toolbar_btn(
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
                            t_files.handle.list_files(t_files.remote_path.get_untracked());
                        }
                    },
                ))
                .child(
                    toolbar_btn(tr.viewer_keyframe(), false, false, move || {
                        t_idr.handle.request_keyframe();
                    })
                    .tooltip(tip(tr.tip_keyframe())),
                )
                .child(toolbar_btn(tr.viewer_fullscreen(is_full), is_full, false, move || {
                    let next = !t_full.fullscreen.get_untracked();
                    t_full.fullscreen.set(next);
                    win.set_mode(if next {
                        WindowMode::FullScreen
                    } else {
                        WindowMode::Normal
                    });
                }))
                .child(
                    toolbar_btn(tr.viewer_collapse(), false, false, move || {
                        t_coll.toolbar_collapsed.set(true);
                    })
                    .tooltip(tip(tr.tip_collapse_bar())),
                )
                .child(toolbar_btn(tr.viewer_disconnect(), false, true, move || {
                    st_disc.close_session(disc_id);
                })),
        )
}

fn mobile_toolbar(st: AppState, tab: SessionTab, pal: Palette) -> impl IntoElement {
    let tr = st.tr();
    let title = tab.title.get();
    let rtt = tab.rtt_ms.get();
    let touch_mode = tab.touch_mode.get();
    let keys_open = tab.show_mobile_keys.get();
    let ime_open = tab.show_mobile_ime.get();
    let term_open = tab.terminal_mode.get() != TerminalMode::Closed;
    let files_open = tab.show_files.get();

    let st_back = st.clone();
    let t_touch = tab.clone();
    let t_keys = tab.clone();
    let t_ime = tab.clone();
    let t_term = tab.clone();
    let t_files = tab.clone();
    let st_disc = st.clone();
    let disc_id = tab.id;

    view()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_1()
        .px(px(8.0))
        .py(px(6.0))
        .bg(pal.toolbar_bg)
        .border_b_1()
        .border_color(pal.toolbar_border)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    view()
                        .size(px(30.0))
                        .rounded(px(6.0))
                        .bg(rgb(0x243044))
                        .items_center()
                        .justify_center()
                        .on_press(move |_: &PressEvent| st_back.active_tab.set(None))
                        .child(icon_view(Icon::Back, 16.0, "#f8fafc")),
                )
                .child(
                    text(format!("{title} · {rtt}ms"))
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(0xf8fafc)),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .child(toolbar_btn(
                    match touch_mode {
                        TouchControlMode::Direct => tr.touch_direct(),
                        TouchControlMode::Trackpad => tr.touch_trackpad(),
                    },
                    touch_mode == TouchControlMode::Trackpad,
                    false,
                    move || {
                        let next = match t_touch.touch_mode.get_untracked() {
                            TouchControlMode::Direct => TouchControlMode::Trackpad,
                            TouchControlMode::Trackpad => TouchControlMode::Direct,
                        };
                        t_touch.touch_mode.set(next);
                    },
                ))
                .child(toolbar_btn("IME", ime_open, false, move || {
                    let next = !t_ime.show_mobile_ime.get_untracked();
                    t_ime.show_mobile_ime.set(next);
                    if !next {
                        dismiss_keyboard();
                    }
                }))
                .child(toolbar_btn(tr.mobile_keyboard(), keys_open, false, move || {
                    t_keys.show_mobile_keys.update(|v| *v = !*v);
                }))
                .child(toolbar_btn(tr.viewer_terminal(), term_open, false, move || {
                    let next = if t_term.terminal_mode.get_untracked() == TerminalMode::Closed {
                        TerminalMode::Full
                    } else {
                        TerminalMode::Closed
                    };
                    t_term.set_terminal_mode(next);
                }))
                .child(toolbar_btn(tr.viewer_files(), files_open, false, move || {
                    let opening = !t_files.show_files.get_untracked();
                    t_files.show_files.set(opening);
                    if opening && t_files.remote_entries.get_untracked().is_empty() {
                        t_files.files_loading.set(true);
                        t_files.handle.list_files(t_files.remote_path.get_untracked());
                    }
                }))
                .child(toolbar_btn(tr.viewer_disconnect(), false, true, move || {
                    st_disc.close_session(disc_id);
                })),
        )
}

fn desktop_shortcuts_bar(st: AppState, tab: SessionTab, pal: Palette) -> impl IntoElement {
    let tr = st.tr();
    let grab_on = tab.key_grab_enabled.get();
    let supports_grab = st.bridge.supports_key_grab();
    let st_grab = st.clone();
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
                let next = !t_grab.key_grab_enabled.get_untracked();
                t_grab.key_grab_enabled.set(next);
                if next {
                    st_grab.bridge.set_key_grab(Some(t_grab.handle.clone()));
                } else {
                    st_grab.bridge.set_key_grab(None);
                }
            })
        }))
}

fn mobile_ime_bar(st: AppState, tab: SessionTab) -> impl IntoElement {
    let dark = st.dark_mode;
    let lang = st.language;
    let t_send = tab.clone();
    let t_send2 = tab.clone();
    let t_bksp = tab.clone();
    let t_enter = tab.clone();
    let t_clip = tab.clone();

    let do_send = move |t: &SessionTab| {
        let s = t.mobile_ime_text.get_untracked();
        if !s.is_empty() {
            t.handle.send_text(s);
            t.mobile_ime_text.set(String::new());
        } else {
            t.handle.send_key_combo(vec![UnifiedKeyCode::Enter]);
        }
    };

    view()
        .flex_row()
        .items_center()
        .gap_1()
        .px(px(8.0))
        .py(px(6.0))
        .bg(rgb(0x162032))
        .border_b_1()
        .border_color(move || Palette::for_dark(dark.get()).toolbar_border)
        .child(
            styled_input(
                tab.mobile_ime_text,
                move || {
                    crate::i18n::Tr(lang.get())
                        .mobile_ime_placeholder()
                        .to_string()
                },
                false,
                dark,
            )
            .auto_focus(true)
            .return_key_type(ReturnKeyType::Send)
            .submit_behavior(SubmitBehavior::Submit)
            .flex_1()
            .on_submit(move |_: &str| do_send(&t_send)),
        )
        .child(toolbar_btn(
            move || crate::i18n::Tr(lang.get()).send_btn(),
            true,
            false,
            move || do_send(&t_send2),
        ))
        .child(toolbar_btn("⌫", false, false, move || {
            t_bksp.handle.send_key_combo(vec![UnifiedKeyCode::Backspace]);
        }))
        .child(toolbar_btn("↵", false, false, move || {
            t_enter.handle.send_key_combo(vec![UnifiedKeyCode::Enter]);
        }))
        .child(toolbar_btn(
            move || crate::i18n::Tr(lang.get()).send_clipboard(),
            false,
            false,
            move || {
                let h = t_clip.handle.clone();
                spawn(async move {
                    let txt = clipboard_text().await;
                    if !txt.is_empty() {
                        h.send_clipboard_text(txt);
                    }
                });
            },
        ))
}

fn mobile_virtual_keys_bar(tab: SessionTab, tr: crate::i18n::Tr) -> impl IntoElement {
    let ctrl = tab.virtual_ctrl.get();
    let alt = tab.virtual_alt.get();
    let shift = tab.virtual_shift.get();
    let meta = tab.virtual_meta.get();

    let send_with_mods = |key: UnifiedKeyCode| {
        let t = tab.clone();
        move || {
            let mut chord = Vec::new();
            if t.virtual_ctrl.get_untracked() {
                chord.push(UnifiedKeyCode::ControlLeft);
            }
            if t.virtual_alt.get_untracked() {
                chord.push(UnifiedKeyCode::AltLeft);
            }
            if t.virtual_shift.get_untracked() {
                chord.push(UnifiedKeyCode::ShiftLeft);
            }
            if t.virtual_meta.get_untracked() {
                chord.push(UnifiedKeyCode::MetaLeft);
            }
            chord.push(key);
            t.handle.send_key_combo(chord);
            t.virtual_ctrl.set(false);
            t.virtual_alt.set(false);
            t.virtual_shift.set(false);
            t.virtual_meta.set(false);
        }
    };

    let t_ctrl = tab.clone();
    let t_alt = tab.clone();
    let t_shift = tab.clone();
    let t_meta = tab.clone();
    let t_c = tab.clone();
    let t_v = tab.clone();
    let t_cad = tab.clone();
    let t_alttab = tab.clone();
    let t_zoom_reset = tab.clone();

    scroll()
        .horizontal()
        .bg(rgb(0x111827))
        .border_t_1()
        .border_color(rgb(0x263244))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .px(px(8.0))
                .py(px(6.0))
                .child(toolbar_btn("Ctrl", ctrl, false, move || {
                    t_ctrl.virtual_ctrl.update(|v| *v = !*v);
                }))
                .child(toolbar_btn("Alt", alt, false, move || {
                    t_alt.virtual_alt.update(|v| *v = !*v);
                }))
                .child(toolbar_btn("Shift", shift, false, move || {
                    t_shift.virtual_shift.update(|v| *v = !*v);
                }))
                .child(toolbar_btn("Win", meta, false, move || {
                    t_meta.virtual_meta.update(|v| *v = !*v);
                }))
                .child(toolbar_btn("Esc", false, false, send_with_mods(UnifiedKeyCode::Escape)))
                .child(toolbar_btn("Tab", false, false, send_with_mods(UnifiedKeyCode::Tab)))
                .child(toolbar_btn("Enter", false, false, send_with_mods(UnifiedKeyCode::Enter)))
                .child(toolbar_btn(
                    "Bksp",
                    false,
                    false,
                    send_with_mods(UnifiedKeyCode::Backspace),
                ))
                .child(toolbar_btn("Del", false, false, send_with_mods(UnifiedKeyCode::Delete)))
                .child(toolbar_btn("↑", false, false, send_with_mods(UnifiedKeyCode::ArrowUp)))
                .child(toolbar_btn("↓", false, false, send_with_mods(UnifiedKeyCode::ArrowDown)))
                .child(toolbar_btn("←", false, false, send_with_mods(UnifiedKeyCode::ArrowLeft)))
                .child(toolbar_btn("→", false, false, send_with_mods(UnifiedKeyCode::ArrowRight)))
                .child(toolbar_btn("Ctrl+C", false, false, move || {
                    t_c.handle
                        .send_key_combo(vec![UnifiedKeyCode::ControlLeft, UnifiedKeyCode::KeyC]);
                }))
                .child(toolbar_btn("Ctrl+V", false, false, move || {
                    t_v.handle
                        .send_key_combo(vec![UnifiedKeyCode::ControlLeft, UnifiedKeyCode::KeyV]);
                }))
                .child(toolbar_btn("Alt+Tab", false, false, move || {
                    t_alttab
                        .handle
                        .send_key_combo(vec![UnifiedKeyCode::AltLeft, UnifiedKeyCode::Tab]);
                }))
                .child(toolbar_btn("CAD", false, false, move || {
                    t_cad.handle.send_control(ControlMsg::SendCtrlAltDel);
                }))
                .child(toolbar_btn(tr.viewer_fit(), false, false, move || {
                    t_zoom_reset.zoom.set(1.0);
                    t_zoom_reset.pan_x.set(0.0);
                    t_zoom_reset.pan_y.set(0.0);
                    t_zoom_reset.sync_video_transform();
                })),
        )
}

fn video_surface(_st: AppState, tab: SessionTab, mobile: bool) -> impl IntoElement {
    let hub = tab.video_hub.clone();
    let canvas_ref = element_ref();
    let mouse_state = Rc::new(RefCell::new(DesktopMouseState::default()));
    let tracker = Rc::new(RefCell::new(TouchTracker {
        virtual_cursor: (0.5, 0.5),
        ..Default::default()
    }));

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
    let t_mmove = tab.clone();
    let mp_mmove = map_point.clone();
    let ms_mmove = Rc::clone(&mouse_state);
    let t_pdown = tab.clone();
    let mp_pdown = map_point.clone();
    let ms_pdown = Rc::clone(&mouse_state);
    let t_mup = tab.clone();
    let mp_mup = map_point.clone();
    let ms_mup = Rc::clone(&mouse_state);
    let t_ctx = tab.clone();
    let mp_ctx = map_point.clone();
    let ms_ctx = Rc::clone(&mouse_state);
    let t_wheel = tab.clone();
    let t_kdown = tab.clone();
    let t_kup = tab.clone();
    let t_drop = tab.clone();
    let t_touch = tab.clone();
    let mp_touch = map_point.clone();
    let trk_touch = Rc::clone(&tracker);
    let t_long = tab.clone();
    let mp_long = map_point.clone();

    view()
        .element_ref(&canvas_ref)
        .flex_1()
        .w_full()
        .h_full()
        .relative()
        .focusable(true)
        .capture_keys(KeyCapture::All)
        .on_layout(move |b: &Bounds<Points>| {
            t_layout
                .canvas_bounds
                .set((b.size.width.0.max(1.0), b.size.height.0.max(1.0)));
            t_layout.video_hub.request_redraw();
        })
        // Desktop pointer events: full per-button down / drag / up for Left, Right, Middle, Back, Forward
        .on_mouse_move(move |ev: &MouseEvent| {
            if mobile {
                return;
            }
            let (nx, ny) = mp_mmove(ev.position.x.0, ev.position.y.0);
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
            let mut msgs = Vec::with_capacity(2);
            ms_pdown.borrow_mut().on_press_down(nx, ny, &mut msgs);
            for msg in msgs {
                t_pdown.handle.send_control(msg);
            }
        })
        .on_context_menu(move |ev: &ContextMenuEvent| {
            if mobile {
                return;
            }
            canvas_ref.focus();
            let (nx, ny) = mp_ctx(ev.position.x.0, ev.position.y.0);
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
            let mut msgs = Vec::with_capacity(3);
            ms_mup.borrow_mut().on_up(nx, ny, ev.button, &mut msgs);
            for msg in msgs {
                t_mup.handle.send_control(msg);
            }
        })
        .on_wheel(move |ev: &WheelEvent| {
            let (dx, dy) = match ev.delta {
                WheelDelta::Lines(p) => (p.x * 120.0, -p.y * 120.0),
                WheelDelta::Points(p) => (p.x.0 * 3.0, -p.y.0 * 3.0),
            };
            if dx.abs() > 0.01 || dy.abs() > 0.01 {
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
                t_kdown
                    .handle
                    .send_control(ControlMsg::KeyEvent { code, down: true });
            }
        })
        .on_key_up(move |ev: &KeyEvent| {
            if let Some(code) = map_key_event_for_platform(ev, mobile) {
                t_kup
                    .handle
                    .send_control(ControlMsg::KeyEvent { code, down: false });
            }
        })
        // Desktop external drag-and-drop file upload onto canvas
        .on_file_drop(move |ev: &FileDropEvent| {
            let dest = t_drop.remote_path.get_untracked();
            let conflict = t_drop.conflict_policy.get_untracked();
            let mut uploaded = 0usize;
            for uri in &ev.uris {
                if let Some(path) = file_uri_to_path(uri) {
                    t_drop.handle.upload_path(path, dest.clone(), conflict);
                    uploaded += 1;
                }
            }
            if uploaded > 0 {
                t_drop.show_files.set(true);
                t_drop
                    .notice
                    .set(Some(format!("开始上传 {uploaded} 个拖拽文件/目录...")));
            }
        })
        // Mobile long-press -> right click
        .on_long_press(move |ev: &PressEvent| {
            if !mobile {
                return;
            }
            let (nx, ny) = mp_long(ev.position.x.0, ev.position.y.0);
            t_long
                .handle
                .send_control(ControlMsg::MouseMove { x_norm: nx, y_norm: ny });
            t_long.handle.send_control(ControlMsg::MouseButton {
                button: ProtoMouseButton::Right,
                down: true,
            });
            t_long.handle.send_control(ControlMsg::MouseButton {
                button: ProtoMouseButton::Right,
                down: false,
            });
        })
        // Mobile multi-touch: direct touch / trackpad / 2-finger pinch-zoom & scroll
        .on_touch(move |ev: &TouchEvent| {
            if !mobile {
                return;
            }
            let mut trk = trk_touch.borrow_mut();
            let pts = &ev.points;
            match ev.phase {
                TouchPhase::Start => {
                    trk.active_count = pts.len();
                    if pts.len() == 1 {
                        let p = (pts[0].location.x.0, pts[0].location.y.0);
                        trk.start_pos = p;
                        trk.last_pos = p;
                        trk.moved = false;
                        trk.was_multi = false;
                        if t_touch.touch_mode.get_untracked() == TouchControlMode::Direct {
                            let (nx, ny) = mp_touch(p.0, p.1);
                            trk.virtual_cursor = (nx, ny);
                            t_touch
                                .handle
                                .send_control(ControlMsg::MouseMove { x_norm: nx, y_norm: ny });
                        }
                    } else if pts.len() >= 2 {
                        trk.was_multi = true;
                        let p0 = (pts[0].location.x.0, pts[0].location.y.0);
                        let p1 = (pts[1].location.x.0, pts[1].location.y.0);
                        trk.last_pinch_dist = ((p1.0 - p0.0).hypot(p1.1 - p0.1)).max(1.0);
                        trk.last_two_center = ((p0.0 + p1.0) * 0.5, (p0.1 + p1.1) * 0.5);
                    }
                }
                TouchPhase::Move => {
                    if pts.len() >= 2 {
                        trk.was_multi = true;
                        let p0 = (pts[0].location.x.0, pts[0].location.y.0);
                        let p1 = (pts[1].location.x.0, pts[1].location.y.0);
                        let dist = ((p1.0 - p0.0).hypot(p1.1 - p0.1)).max(1.0);
                        let center = ((p0.0 + p1.0) * 0.5, (p0.1 + p1.1) * 0.5);
                        let ratio = dist / trk.last_pinch_dist.max(1.0);
                        let dx = center.0 - trk.last_two_center.0;
                        let dy = center.1 - trk.last_two_center.1;

                        if (ratio - 1.0).abs() > 0.025 {
                            let new_zoom = (t_touch.zoom.get_untracked() * ratio).clamp(1.0, 4.5);
                            t_touch.zoom.set(new_zoom);
                            t_touch.pan_x.update(|px| *px += dx);
                            t_touch.pan_y.update(|py| *py += dy);
                            t_touch.sync_video_transform();
                        } else if t_touch.zoom.get_untracked() > 1.05 {
                            t_touch.pan_x.update(|px| *px += dx);
                            t_touch.pan_y.update(|py| *py += dy);
                            t_touch.sync_video_transform();
                        } else if dy.abs() > 1.5 || dx.abs() > 1.5 {
                            t_touch.handle.send_control(ControlMsg::MouseWheel {
                                dx: dx * 3.0,
                                dy: dy * 4.0,
                            });
                        }
                        trk.last_pinch_dist = dist;
                        trk.last_two_center = center;
                    } else if pts.len() == 1 && !trk.was_multi {
                        let p = (pts[0].location.x.0, pts[0].location.y.0);
                        let dx = p.0 - trk.last_pos.0;
                        let dy = p.1 - trk.last_pos.1;
                        if (p.0 - trk.start_pos.0).hypot(p.1 - trk.start_pos.1) > 8.0 {
                            if !trk.moved
                                && t_touch.touch_mode.get_untracked() == TouchControlMode::Direct
                            {
                                t_touch.handle.send_control(ControlMsg::MouseButton {
                                    button: ProtoMouseButton::Left,
                                    down: true,
                                });
                            }
                            trk.moved = true;
                        }
                        match t_touch.touch_mode.get_untracked() {
                            TouchControlMode::Direct => {
                                let (nx, ny) = mp_touch(p.0, p.1);
                                trk.virtual_cursor = (nx, ny);
                                t_touch.handle.send_control(ControlMsg::MouseMove {
                                    x_norm: nx,
                                    y_norm: ny,
                                });
                            }
                            TouchControlMode::Trackpad => {
                                let (cw, ch) = t_touch.canvas_bounds.get_untracked();
                                let nx = (trk.virtual_cursor.0 + dx / cw.max(1.0) * 1.4)
                                    .clamp(0.0, 1.0);
                                let ny = (trk.virtual_cursor.1 + dy / ch.max(1.0) * 1.4)
                                    .clamp(0.0, 1.0);
                                trk.virtual_cursor = (nx, ny);
                                t_touch.handle.send_control(ControlMsg::MouseMove {
                                    x_norm: nx,
                                    y_norm: ny,
                                });
                            }
                        }
                        trk.last_pos = p;
                    }
                }
                TouchPhase::End | TouchPhase::Cancel => {
                    if !trk.was_multi {
                        if trk.moved {
                            if t_touch.touch_mode.get_untracked() == TouchControlMode::Direct {
                                t_touch.handle.send_control(ControlMsg::MouseButton {
                                    button: ProtoMouseButton::Left,
                                    down: false,
                                });
                            }
                        } else if ev.phase == TouchPhase::End {
                            let (nx, ny) = trk.virtual_cursor;
                            t_touch.handle.send_control(ControlMsg::MouseMove {
                                x_norm: nx,
                                y_norm: ny,
                            });
                            t_touch.handle.send_control(ControlMsg::MouseButton {
                                button: ProtoMouseButton::Left,
                                down: true,
                            });
                            t_touch.handle.send_control(ControlMsg::MouseButton {
                                button: ProtoMouseButton::Left,
                                down: false,
                            });
                        }
                    }
                    trk.active_count = 0;
                    trk.moved = false;
                }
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

fn terminal_panel(st: AppState, tab: SessionTab) -> impl IntoElement {
    let lang = st.language;
    let mode_sig = tab.terminal_mode;
    let t_hdr = tab.clone();
    let t_data = tab.clone();
    let t_resize = tab.clone();
    let t_flush = tab.clone();

    // Flush any bytes that arrived before the native Terminal widget mounted.
    spawn(async move {
        t_flush.flush_pending_terminal_output();
    });

    // Reactive height + flex_grow keep `nsh_base::terminal()` mounted across Split <-> Full!
    view()
        .w_full()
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
                .py(px(5.0))
                .bg(rgb(0x111827))
                .border_b_1()
                .border_color(rgb(0x263244))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(icon_view(Icon::Terminal, 14.0, "#60a5fa"))
                        .child(
                            text(tr.terminal_title())
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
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
                            t_restart.open_or_restart_terminal(100, 24);
                        }))
                        .child(toolbar_btn(tr.terminal_full(full), full, false, move || {
                            let next = if full {
                                TerminalMode::Split
                            } else {
                                TerminalMode::Full
                            };
                            t_full.set_terminal_mode(next);
                        }))
                        .child(toolbar_btn(tr.close(), false, false, move || {
                            t_close.set_terminal_mode(TerminalMode::Closed);
                        })),
                )
        }))
        // Built-in NSH cross-platform Terminal (mounted ONCE for the terminal session lifetime!)
        .child(
            nsh_base::terminal()
                .component_ref(&tab.term_ref)
                .flex_1()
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
                        let tid = t_resize.term_id.get_untracked();
                        let c = cols.clamp(20, 400) as u16;
                        let r = rows.clamp(6, 200) as u16;
                        if tid > 0 && t_resize.term_open_sent.get_untracked() {
                            t_resize.handle.terminal_resize(tid, c, r);
                        }
                    }
                }),
        )
}

fn connection_info_popover(
    tab: SessionTab,
    tr: crate::i18n::Tr,
    pal: Palette,
) -> impl IntoElement {
    let (rw, rh) = tab.remote_size.get();
    let t_close = tab.clone();
    view()
        .absolute()
        .top(px(8.0))
        .left(px(12.0))
        .w(px(280.0))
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
        ))
}

fn resolution_popover(tab: SessionTab, tr: crate::i18n::Tr, pal: Palette) -> impl IntoElement {
    let modes = tab.modes.get();
    let (cur_w, cur_h) = tab.remote_size.get();
    let is_headless = tab.is_headless.get();
    let init_res = tab.initial_res.get();
    let (cw, ch) = tab.canvas_bounds.get();
    let scale = pixel_ratio().max(1.0);
    let local_w = (cw * scale).round() as u32;
    let local_h = (ch * scale).round() as u32;
    let best_match = choose_best_resolution(&modes, local_w, local_h);

    let t_close = tab.clone();
    let t_match = tab.clone();
    let t_restore = tab.clone();

    view()
        .absolute()
        .top(px(8.0))
        .left(px(160.0))
        .w(px(270.0))
        .max_h(px(380.0))
        .p(px(12.0))
        .rounded(px(12.0))
        .bg(pal.surface)
        .border_1()
        .border_color(pal.border)
        .shadow_xl()
        .gap_2()
        .child(popover_header(tr.resolution_title(), pal, move || {
            t_close.show_res_menu.set(false);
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
        .child(
            scroll().max_h(px(220.0)).child(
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
            ),
        )
        .children((is_headless && modes.len() <= 1).then(|| {
            text(tr.resolution_headless_hint())
                .text_size(px(11.5))
                .text_color(pal.warning)
        }))
}

fn tunnels_popover(st: AppState, tab: SessionTab) -> impl IntoElement {
    let dark = st.dark_mode;
    let lang = st.language;
    let t_close = tab.clone();
    let t_add = tab.clone();
    let t_rules = tab.clone();

    view()
        .absolute()
        .top(px(8.0))
        .right(px(12.0))
        .w(px(360.0))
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
                let lp = t_add
                    .tunnel_local_port
                    .get_untracked()
                    .trim()
                    .parse::<u16>()
                    .unwrap_or(0);
                let host = t_add.tunnel_target_host.get_untracked().trim().to_string();
                let tp = t_add
                    .tunnel_target_port
                    .get_untracked()
                    .trim()
                    .parse::<u16>()
                    .unwrap_or(0);
                if lp > 0 && tp > 0 && !host.is_empty() {
                    t_add.handle.add_tunnel(lp, host, tp);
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
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(pal.fg),
                                    )
                                    .child(
                                        text(format!(
                                            "活跃 {} · ↑{}B ↓{}B",
                                            r.active_conns, r.bytes_up, r.bytes_down
                                        ))
                                        .text_size(px(11.0))
                                        .text_color(pal.muted),
                                    ),
                            )
                            .child(icon_btn(
                                Icon::Trash,
                                14.0,
                                pal.muted_hex,
                                pal.danger_bg,
                                Some(tr.tip_stop_tunnel()),
                                move || t_rm.handle.remove_tunnel(rid),
                            ))
                    }))
            })),
        )
}

fn files_drawer(st: AppState, tab: SessionTab, mobile: bool) -> impl IntoElement {
    let app_owner = st.app_owner;
    let dark = st.dark_mode;
    let lang = st.language;

    let t_drop = tab.clone();
    let t_hdr = tab.clone();
    let t_path = tab.clone();
    let t_ul_file = tab.clone();
    let t_ul_dir = tab.clone();
    let t_mkdir = tab.clone();
    let t_mkdir2 = tab.clone();
    let t_entries = tab.clone();
    let t_xfers = tab.clone();

    view()
        .w(if mobile {
            DefiniteLength::Fraction(Percentage(0.88))
        } else {
            px(380.0).into()
        })
        .h_full()
        .bg(move || Palette::for_dark(dark.get()).surface)
        .border_l_1()
        .border_color(move || Palette::for_dark(dark.get()).border)
        .shadow_xl()
        .on_file_drop(move |ev: &FileDropEvent| {
            let dest = t_drop.remote_path.get_untracked();
            let pol = t_drop.conflict_policy.get_untracked();
            for uri in &ev.uris {
                if let Some(p) = file_uri_to_path(uri) {
                    t_drop.handle.upload_path(p, dest.clone(), pol);
                }
            }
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
                .py(px(10.0))
                .border_b_1()
                .border_color(pal.border)
                .child(
                    text(tr.remote_files_title())
                        .text_size(px(14.0))
                        .font_weight(FontWeight::BOLD)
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
                            pal.fg_hex,
                            pal.hover_surface,
                            Some(tr.close()),
                            move || t_close.show_files.set(false),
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
                                app_owner.run(|| {
                                    spawn(async move {
                                        let dest = t.remote_path.get_untracked();
                                        let pol = t.conflict_policy.get_untracked();
                                        if is_mobile() {
                                            let picked = pick_files(
                                                nsh_core::picker::FilePickRequest::default(),
                                            )
                                            .await;
                                            for f in picked {
                                                if let Some(path) = persist_picked_file(&f) {
                                                    t.handle.upload_path(path, dest.clone(), pol);
                                                }
                                            }
                                        } else if let Ok(paths) = file_dialog().open_files().await {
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
                                    app_owner.run(|| {
                                        spawn(async move {
                                            let dest = t.remote_path.get_untracked();
                                            let pol = t.conflict_policy.get_untracked();
                                            if let Ok(Some(dir)) =
                                                file_dialog().open_folder().await
                                            {
                                                t.handle.upload_path(dir, dest, pol);
                                            }
                                        });
                                    });
                                },
                            )
                        })),
                )
                .child(
                    view()
                        .flex_row()
                        .gap_1()
                        .child(
                            styled_input(
                                tab.mkdir_text,
                                move || {
                                    crate::i18n::Tr(lang.get())
                                        .new_folder_placeholder()
                                        .to_string()
                                },
                                false,
                                dark,
                            )
                            .flex_1()
                            .on_submit(move |_: &str| do_mkdir(&t_mkdir)),
                        )
                        .child(action_btn(
                            move || crate::i18n::Tr(lang.get()).create_folder(),
                            move || Palette::for_dark(dark.get()).surface_alt,
                            move || Palette::for_dark(dark.get()).fg,
                            None,
                            move || do_mkdir(&t_mkdir2),
                        )),
                ),
        )
        // Remote file list (uses native OS alert dialogs for Rename & Delete confirmation!)
        .child(
            scroll().flex_1().child(dynamic(move || {
                let pal = Palette::for_dark(dark.get());
                let tr = crate::i18n::Tr(lang.get());
                let entries = t_entries.remote_entries.get();
                let loading = t_entries.files_loading.get();
                let err = t_entries.files_error.get();

                view()
                    .p(px(8.0))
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

                        let ep = entry.path.clone();
                        let ep_dl = entry.path.clone();
                        let ep_rn = entry.path.clone();
                        let ep_del = entry.path.clone();
                        let ename = entry.name.clone();
                        let ename_rn = entry.name.clone();
                        let ename_del = entry.name.clone();
                        let is_dir = entry.is_dir;

                        view()
                            .p(px(8.0))
                            .rounded(px(8.0))
                            .bg(pal.surface_alt)
                            .hover(move |s| s.bg(pal.hover_surface))
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                view()
                                    .flex_1()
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
                                        if is_dir { "#f59e0b" } else { pal.muted_hex },
                                    ))
                                    .child(
                                        text(ename)
                                            .flex_1()
                                            .text_size(px(12.5))
                                            .text_color(pal.fg),
                                    ),
                            )
                            .child(
                                view()
                                    .flex_row()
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
                                            let t = t_rn.clone();
                                            let old_path = ep_rn.clone();
                                            let answer = alert_dialog()
                                                .title(tr.rename())
                                                .input(
                                                    AlertDialogInput::new()
                                                        .default_value(ename_rn.clone())
                                                        .select_text_on_focus(true)
                                                        .required(true),
                                                )
                                                .cancel("cancel", tr.cancel())
                                                .action("rename", tr.rename())
                                                .show();
                                            app_owner.run(|| {
                                                spawn(async move {
                                                    if let Ok(res) = answer.await {
                                                        if res.action.as_deref() == Some("rename") {
                                                            if let Some(new_name) = res
                                                                .value
                                                                .map(|s| s.trim().to_string())
                                                                .filter(|s| !s.is_empty())
                                                            {
                                                                let new_path = join_remote_sibling(
                                                                    &old_path, &new_name,
                                                                );
                                                                t.handle.rename_remote(
                                                                    old_path, new_path,
                                                                );
                                                                t.handle.list_files(
                                                                    t.remote_path.get_untracked(),
                                                                );
                                                            }
                                                        }
                                                    }
                                                });
                                            });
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
                                                        t.handle.delete_remote(target_path);
                                                        t.handle.list_files(
                                                            t.remote_path.get_untracked(),
                                                        );
                                                    }
                                                });
                                            });
                                        },
                                    )),
                            )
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
                    .border_t_1()
                    .border_color(pal.border)
                    .gap_1()
                    .child(
                        text(tr.transfers_title())
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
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
                .font_weight(FontWeight::BOLD)
                .text_color(pal.fg),
        )
        .child(icon_btn(
            Icon::Close,
            14.0,
            pal.muted_hex,
            pal.hover_surface,
            None,
            on_close,
        ))
}

fn do_mkdir(tab: &SessionTab) {
    let name = tab.mkdir_text.get_untracked().trim().to_string();
    if name.is_empty() {
        return;
    }
    let cur = tab.remote_path.get_untracked();
    let full = join_remote_child(&cur, &name);
    tab.handle.mkdir(full);
    tab.mkdir_text.set(String::new());
    tab.handle.list_files(cur);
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

fn persist_picked_file(f: &nsh_core::picker::PickedFile) -> Option<PathBuf> {
    let dir = std::env::temp_dir().join("relaydesk-upload");
    let _ = std::fs::create_dir_all(&dir);
    let safe_name = f
        .name
        .chars()
        .map(|c| if c == '/' || c == '\\' || c == '\0' { '_' } else { c })
        .collect::<String>();
    let name = if safe_name.is_empty() {
        "upload.bin".to_string()
    } else {
        safe_name
    };
    let path = dir.join(name);
    std::fs::write(&path, f.data.bytes()).ok()?;
    Some(path)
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
                .font_weight(FontWeight::MEDIUM)
                .text_color(pal.fg),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_mouse_supports_right_and_middle_hold_drag_and_stationary_clicks() {
        let mut st = DesktopMouseState::default();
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
    }
}
