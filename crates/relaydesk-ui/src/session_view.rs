use crate::icons::{Icon, icon_view};
use crate::keymap::map_key_event;
use crate::state::{AppState, SessionTab, TerminalMode, TouchControlMode};
use crate::theme::{Palette, action_btn, is_mobile, styled_input, toolbar_btn};
use crate::video_renderer::{RemoteVideoRenderer, ScaleMode, VideoViewportRect, choose_best_resolution};
use nsh_base::TerminalEvent;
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
pub fn session_view(st: AppState, tab: SessionTab) -> impl IntoElement {
    let win = current_window();
    let st_dyn = st.clone();
    let tab_dyn = tab.clone();

    dynamic(move || {
        let pal = Palette::for_dark(st_dyn.dark_mode.get());
        let tr = st_dyn.tr();
        let mobile = is_mobile();
        let collapsed = tab_dyn.toolbar_collapsed.get();
        let term_mode = tab_dyn.terminal_mode.get();
        let show_files = tab_dyn.show_files.get();
        let show_tunnels = tab_dyn.show_tunnels.get();
        let show_shortcuts = tab_dyn.show_shortcuts.get();
        let show_conn_info = tab_dyn.show_conn_info.get();
        let show_res_menu = tab_dyn.show_res_menu.get();
        let show_mobile_keys = tab_dyn.show_mobile_keys.get();
        let show_mobile_ime = tab_dyn.show_mobile_ime.get();
        let reconnecting = tab_dyn.reconnecting.get();
        let disconnected = tab_dyn.disconnected.get();
        let notice = tab_dyn.notice.get();

        let tab_expand = tab_dyn.clone();
        let tab_rec = tab_dyn.clone();
        let st_disc_close = st_dyn.clone();
        let disc_tab_id = tab_dyn.id;
        let tab_notice_close = tab_dyn.clone();

        view()
            .flex_1()
            .bg(pal.canvas_bg)
            // Top remote toolbar (or hidden when collapsed)
            .children((!collapsed).then(|| {
                if mobile {
                    mobile_toolbar(st_dyn.clone(), tab_dyn.clone(), pal).into_element()
                } else {
                    desktop_toolbar(st_dyn.clone(), tab_dyn.clone(), win.clone(), pal)
                        .into_element()
                }
            }))
            // Desktop expandable shortcuts bar
            .children((!mobile && !collapsed && show_shortcuts).then(|| {
                desktop_shortcuts_bar(st_dyn.clone(), tab_dyn.clone(), pal)
            }))
            // Mobile soft keyboard text input bar
            .children((mobile && show_mobile_ime).then(|| {
                mobile_ime_bar(tab_dyn.clone(), tr, pal)
            }))
            // Reconnecting banner
            .children(reconnecting.map(|(attempt, delay_secs, reason)| {
                let t = tab_rec.clone();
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
            }))
            // Session notice bar
            .children(notice.map(|msg| {
                let t = tab_notice_close.clone();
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
                            .on_press(move |_: &PressEvent| t.notice.set(None))
                            .child(icon_view(Icon::Close, 13.0, "#e0f2fe")),
                    )
            }))
            // Main workspace area: video canvas + optional split/full terminal + optional files side drawer
            .child(
                view()
                    .flex_1()
                    .flex_row()
                    .relative()
                    .overflow_hidden()
                    // Left/center column: video + optional split terminal
                    .child(
                        view()
                            .flex_1()
                            .h_full()
                            .relative()
                            // Video surface (hidden in Full terminal mode)
                            .children((term_mode != TerminalMode::Full).then(|| {
                                video_surface(st_dyn.clone(), tab_dyn.clone(), mobile)
                            }))
                            // Split or Full Native Remote Terminal
                            .children((term_mode != TerminalMode::Closed).then(|| {
                                terminal_panel(tab_dyn.clone(), tr, term_mode == TerminalMode::Full)
                            }))
                            // Floating expand pill when toolbar is collapsed
                            .children(collapsed.then(|| {
                                let t = tab_expand.clone();
                                view()
                                    .absolute()
                                    .top(px(10.0))
                                    .left(px(12.0))
                                    .child(toolbar_btn(
                                        tr.viewer_expand_toolbar(),
                                        false,
                                        false,
                                        move || t.toolbar_collapsed.set(false),
                                    ))
                            }))
                            // Disconnected overlay
                            .children(disconnected.map(|reason| {
                                let st_c = st_disc_close.clone();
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
                                                move || st_c.close_session(disc_tab_id),
                                            )),
                                    )
                            })),
                    )
                    // Connection details popover
                    .children(show_conn_info.then(|| {
                        connection_info_popover(tab_dyn.clone(), tr, pal)
                    }))
                    // Resolution picker popover
                    .children(show_res_menu.then(|| {
                        resolution_popover(tab_dyn.clone(), tr, pal)
                    }))
                    // TCP Tunnels popover
                    .children(show_tunnels.then(|| {
                        tunnels_popover(tab_dyn.clone(), tr, pal)
                    }))
                    // Remote Files Drawer
                    .children(show_files.then(|| {
                        files_drawer(tab_dyn.clone(), tr, pal, mobile)
                    })),
            )
            // Android floating virtual shortcut/key bar at bottom
            .children((mobile && show_mobile_keys).then(|| {
                mobile_virtual_keys_bar(tab_dyn.clone(), tr)
            }))
    })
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
        // Left: hostname + RTT health pill + display switcher + resolution button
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
                        .active(|s| s.opacity(0.75))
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
                    view()
                        .flex_row()
                        .gap_1()
                        .children(displays.iter().map(|d| {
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
                })),
        )
        // Right: controls
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_1()
                .child(toolbar_btn(tr.quality_short(preset), false, false, move || {
                    let next = preset.next();
                    t_qual.quality_preset.set(next);
                    t_qual.handle.set_quality_preset(next);
                }))
                .child(toolbar_btn(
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
                ))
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
                .child(toolbar_btn(tr.viewer_keyframe(), false, false, move || {
                    t_idr.handle.request_keyframe();
                }))
                .child(toolbar_btn(tr.viewer_fullscreen(is_full), is_full, false, move || {
                    let next = !t_full.fullscreen.get_untracked();
                    t_full.fullscreen.set(next);
                    win.set_mode(if next {
                        WindowMode::FullScreen
                    } else {
                        WindowMode::Normal
                    });
                }))
                .child(toolbar_btn(tr.viewer_collapse(), false, false, move || {
                    t_coll.toolbar_collapsed.set(true);
                }))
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
                    t_ime.show_mobile_ime.update(|v| *v = !*v);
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

fn mobile_ime_bar(tab: SessionTab, tr: crate::i18n::Tr, pal: Palette) -> impl IntoElement {
    let t_send = tab.clone();
    let t_send2 = tab.clone();
    let t_clip = tab.clone();

    let do_send = move |t: &SessionTab| {
        let s = t.mobile_ime_text.get_untracked();
        if !s.is_empty() {
            t.handle.send_text(s);
            t.mobile_ime_text.set(String::new());
        }
    };

    view()
        .flex_row()
        .items_center()
        .gap_2()
        .px(px(8.0))
        .py(px(6.0))
        .bg(rgb(0x162032))
        .border_b_1()
        .border_color(pal.toolbar_border)
        .child(
            styled_input(tab.mobile_ime_text, tr.mobile_ime_placeholder(), false, pal)
                .flex_1()
                .on_submit(move |_: &str| do_send(&t_send)),
        )
        .child(toolbar_btn(tr.send_btn(), true, false, move || {
            do_send(&t_send2);
        }))
        .child(toolbar_btn(tr.send_clipboard(), false, false, move || {
            let h = t_clip.handle.clone();
            spawn(async move {
                let txt = clipboard_text().await;
                if !txt.is_empty() {
                    h.send_clipboard_text(txt);
                }
            });
        }))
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
                .child(toolbar_btn("Bksp", false, false, send_with_mods(UnifiedKeyCode::Backspace)))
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
    let t_pdown = tab.clone();
    let mp_pdown = map_point.clone();
    let t_mup = tab.clone();
    let mp_mup = map_point.clone();
    let t_aux = tab.clone();
    let mp_aux = map_point.clone();
    let t_ctx = tab.clone();
    let mp_ctx = map_point.clone();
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
        // Desktop pointer events
        .on_mouse_move(move |ev: &MouseEvent| {
            if mobile {
                return;
            }
            let (nx, ny) = mp_mmove(ev.position.x.0, ev.position.y.0);
            t_mmove
                .handle
                .send_control(ControlMsg::MouseMove { x_norm: nx, y_norm: ny });
        })
        .on_press_down(move |ev: &PressEvent| {
            if mobile {
                return;
            }
            let (nx, ny) = mp_pdown(ev.position.x.0, ev.position.y.0);
            t_pdown
                .handle
                .send_control(ControlMsg::MouseMove { x_norm: nx, y_norm: ny });
            t_pdown.handle.send_control(ControlMsg::MouseButton {
                button: ProtoMouseButton::Left,
                down: true,
            });
        })
        .on_mouse_up(move |ev: &MouseEvent| {
            if mobile {
                return;
            }
            let (nx, ny) = mp_mup(ev.position.x.0, ev.position.y.0);
            let btn = match ev.button {
                Some(MouseButton::Right) => ProtoMouseButton::Right,
                Some(MouseButton::Middle) => ProtoMouseButton::Middle,
                Some(MouseButton::Back) => ProtoMouseButton::Back,
                Some(MouseButton::Forward) => ProtoMouseButton::Forward,
                _ => ProtoMouseButton::Left,
            };
            t_mup
                .handle
                .send_control(ControlMsg::MouseMove { x_norm: nx, y_norm: ny });
            t_mup.handle.send_control(ControlMsg::MouseButton {
                button: btn,
                down: false,
            });
        })
        .on_aux_click(move |ev: &AuxClickEvent| {
            if mobile {
                return;
            }
            let (nx, ny) = mp_aux(ev.position.x.0, ev.position.y.0);
            let btn = match ev.button {
                AuxClickButton::Right => ProtoMouseButton::Right,
                AuxClickButton::Middle => ProtoMouseButton::Middle,
                AuxClickButton::Back => ProtoMouseButton::Back,
                AuxClickButton::Forward => ProtoMouseButton::Forward,
                AuxClickButton::Other(_) => return,
            };
            t_aux
                .handle
                .send_control(ControlMsg::MouseMove { x_norm: nx, y_norm: ny });
            t_aux.handle.send_control(ControlMsg::MouseButton {
                button: btn,
                down: true,
            });
            t_aux.handle.send_control(ControlMsg::MouseButton {
                button: btn,
                down: false,
            });
        })
        .on_context_menu(move |ev: &ContextMenuEvent| {
            if mobile {
                return;
            }
            let (nx, ny) = mp_ctx(ev.position.x.0, ev.position.y.0);
            t_ctx
                .handle
                .send_control(ControlMsg::MouseMove { x_norm: nx, y_norm: ny });
            t_ctx.handle.send_control(ControlMsg::MouseButton {
                button: ProtoMouseButton::Right,
                down: true,
            });
            t_ctx.handle.send_control(ControlMsg::MouseButton {
                button: ProtoMouseButton::Right,
                down: false,
            });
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
        // Keyboard forwarding (physical DOM code -> UnifiedKeyCode)
        .on_key_down(move |ev: &KeyEvent| {
            if ev.is_composing {
                return;
            }
            if let Some(code) = map_key_event(ev) {
                t_kdown
                    .handle
                    .send_control(ControlMsg::KeyEvent { code, down: true });
            }
        })
        .on_key_up(move |ev: &KeyEvent| {
            if ev.is_composing {
                return;
            }
            if let Some(code) = map_key_event(ev) {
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
                            // Clean single-finger tap -> left click at cursor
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

fn terminal_panel(tab: SessionTab, tr: crate::i18n::Tr, full: bool) -> impl IntoElement {
    let exit_msg = tab.term_exit_msg.get();
    let t_full = tab.clone();
    let t_restart = tab.clone();
    let t_close = tab.clone();
    let t_data = tab.clone();
    let t_resize = tab.clone();
    let t_flush = tab.clone();

    // Flush any bytes that arrived before the native Terminal widget mounted.
    spawn(async move {
        t_flush.flush_pending_terminal_output();
    });

    view()
        .w_full()
        .when(full, |v| v.flex_1())
        .when(!full, |v| v.h(px(300.0)))
        .bg(rgb(0x0b0f17))
        .border_t_1()
        .border_color(rgb(0x263244))
        // Terminal header
        .child(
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
                ),
        )
        // Built-in NSH cross-platform Terminal (full native IME & ANSI colors on Desktop + Android!)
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
        .gap_2()
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    text(tr.conn_info_title())
                        .text_size(px(13.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(pal.fg),
                )
                .child(
                    view()
                        .on_press(move |_: &PressEvent| t_close.show_conn_info.set(false))
                        .child(icon_view(Icon::Close, 14.0, pal.muted_hex)),
                ),
        )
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
        .gap_2()
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    text(tr.resolution_title())
                        .text_size(px(13.5))
                        .font_weight(FontWeight::BOLD)
                        .text_color(pal.fg),
                )
                .child(
                    view()
                        .on_press(move |_: &PressEvent| t_close.show_res_menu.set(false))
                        .child(icon_view(Icon::Close, 14.0, pal.muted_hex)),
                ),
        )
        .children(best_match.map(|m| {
            action_btn(
                tr.resolution_match_local(m.width, m.height),
                pal.primary,
                pal.primary_fg,
                None,
                move || {
                    t_match.res_switching.set(true);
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
                    t_restore.res_switching.set(true);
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
                            t_m.res_switching.set(true);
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

fn tunnels_popover(tab: SessionTab, tr: crate::i18n::Tr, pal: Palette) -> impl IntoElement {
    let rules = tab.tunnels.get();
    let t_close = tab.clone();
    let t_add = tab.clone();

    view()
        .absolute()
        .top(px(8.0))
        .right(px(12.0))
        .w(px(360.0))
        .max_h(px(420.0))
        .p(px(14.0))
        .rounded(px(12.0))
        .bg(pal.surface)
        .border_1()
        .border_color(pal.border)
        .gap_3()
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    text(tr.tunnels_title())
                        .text_size(px(14.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(pal.fg),
                )
                .child(
                    view()
                        .on_press(move |_: &PressEvent| t_close.show_tunnels.set(false))
                        .child(icon_view(Icon::Close, 14.0, pal.muted_hex)),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .child(styled_input(tab.tunnel_local_port, "Local", false, pal).w(px(76.0)))
                .child(styled_input(tab.tunnel_target_host, "127.0.0.1", false, pal).flex_1())
                .child(styled_input(tab.tunnel_target_port, "Port", false, pal).w(px(72.0))),
        )
        .child(action_btn(
            tr.tunnel_add(),
            pal.primary,
            pal.primary_fg,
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
            scroll().max_h(px(220.0)).child(
                view()
                    .gap_2()
                    .children(rules.is_empty().then(|| {
                        text(tr.tunnel_empty())
                            .text_size(px(12.0))
                            .text_color(pal.muted)
                    }))
                    .children(rules.into_iter().map(|r| {
                        let t_rm = tab.clone();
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
                            .child(
                                view()
                                    .p(px(4.0))
                                    .on_press(move |_: &PressEvent| t_rm.handle.remove_tunnel(rid))
                                    .child(icon_view(Icon::Trash, 14.0, pal.muted_hex)),
                            )
                    })),
            ),
        )
}

fn files_drawer(
    tab: SessionTab,
    tr: crate::i18n::Tr,
    pal: Palette,
    mobile: bool,
) -> impl IntoElement {
    let cur_path = tab.remote_path.get();
    let parent = tab.remote_parent.get();
    let entries = tab.remote_entries.get();
    let loading = tab.files_loading.get();
    let err = tab.files_error.get();
    let transfers = tab.transfers.get();
    let conflict = tab.conflict_policy.get();
    let renaming = tab.renaming_path.get();
    let confirm_del = tab.confirm_delete_path.get();

    let t_close = tab.clone();
    let t_up = tab.clone();
    let t_ref = tab.clone();
    let t_ul_file = tab.clone();
    let t_ul_dir = tab.clone();
    let t_conflict = tab.clone();
    let t_mkdir = tab.clone();
    let t_mkdir2 = tab.clone();
    let t_drop = tab.clone();

    let conflict_label = match conflict {
        FileConflictPolicy::Rename => tr.pick("冲突:重命名", "Conflict:Rename"),
        FileConflictPolicy::Overwrite => tr.pick("冲突:覆盖", "Conflict:Overwrite"),
        FileConflictPolicy::Skip => tr.pick("冲突:跳过", "Conflict:Skip"),
    };

    view()
        .w(if mobile {
            DefiniteLength::Fraction(Percentage(0.88))
        } else {
            px(380.0).into()
        })
        .h_full()
        .bg(pal.surface)
        .border_l_1()
        .border_color(pal.border)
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
        .child(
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
                        .child(
                            view()
                                .size(px(30.0))
                                .items_center()
                                .justify_center()
                                .on_press(move |_: &PressEvent| t_close.show_files.set(false))
                                .child(icon_view(Icon::Close, 15.0, pal.fg_hex)),
                        ),
                ),
        )
        // Path & upload controls
        .child(
            view()
                .p(px(10.0))
                .gap_2()
                .border_b_1()
                .border_color(pal.border)
                .child(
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
                                cur_path.clone()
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
                        )),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap_1()
                        .child(action_btn(
                            tr.upload_files(),
                            pal.primary,
                            pal.primary_fg,
                            None,
                            move || {
                                let t = t_ul_file.clone();
                                spawn(async move {
                                    let dest = t.remote_path.get_untracked();
                                    let pol = t.conflict_policy.get_untracked();
                                    if is_mobile() {
                                        let picked =
                                            pick_files(nsh_core::picker::FilePickRequest::default())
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
                            },
                        ))
                        .children((!mobile).then(|| {
                            action_btn(
                                tr.upload_folder(),
                                pal.surface_alt,
                                pal.fg,
                                Some(pal.border),
                                move || {
                                    let t = t_ul_dir.clone();
                                    spawn(async move {
                                        let dest = t.remote_path.get_untracked();
                                        let pol = t.conflict_policy.get_untracked();
                                        if let Ok(Some(dir)) = file_dialog().open_folder().await {
                                            t.handle.upload_path(dir, dest, pol);
                                        }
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
                                tr.new_folder_placeholder(),
                                false,
                                pal,
                            )
                            .flex_1()
                            .on_submit(move |_: &str| do_mkdir(&t_mkdir)),
                        )
                        .child(action_btn(
                            tr.create_folder(),
                            pal.surface_alt,
                            pal.fg,
                            Some(pal.border),
                            move || do_mkdir(&t_mkdir2),
                        )),
                ),
        )
        // Remote file list
        .child(
            scroll().flex_1().child(
                view()
                    .p(px(8.0))
                    .gap_1()
                    .children(err.map(|e| {
                        text(e).text_size(px(12.0)).text_color(pal.danger)
                    }))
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
                        let is_renaming = renaming.as_deref() == Some(entry.path.as_str());
                        let is_confirm_del = confirm_del.as_deref() == Some(entry.path.as_str());
                        let t_open = tab.clone();
                        let t_dl = tab.clone();
                        let t_rn_start = tab.clone();
                        let t_rn_go = tab.clone();
                        let t_del = tab.clone();
                        let t_del_ok = tab.clone();
                        let t_del_no = tab.clone();

                        let ep = entry.path.clone();
                        let ep_dl = entry.path.clone();
                        let ep_rn = entry.path.clone();
                        let ep_rn2 = entry.path.clone();
                        let ep_del = entry.path.clone();
                        let ep_del2 = entry.path.clone();
                        let ename = entry.name.clone();
                        let ename_rn = entry.name.clone();
                        let is_dir = entry.is_dir;

                        view()
                            .p(px(8.0))
                            .rounded(px(8.0))
                            .bg(pal.surface_alt)
                            .gap_1()
                            .child(
                                view()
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
                                                    t_dl.handle.download_path(
                                                        ep_dl.clone(),
                                                        dst,
                                                        pol,
                                                    );
                                                },
                                            ))
                                            .child(action_btn(
                                                tr.rename(),
                                                pal.surface,
                                                pal.muted,
                                                Some(pal.border),
                                                move || {
                                                    t_rn_start.renaming_path.set(Some(ep_rn.clone()));
                                                    t_rn_start.rename_text.set(ename_rn.clone());
                                                },
                                            ))
                                            .child(action_btn(
                                                tr.delete(),
                                                pal.danger_bg,
                                                pal.danger,
                                                None,
                                                move || {
                                                    t_del
                                                        .confirm_delete_path
                                                        .set(Some(ep_del.clone()));
                                                },
                                            )),
                                    ),
                            )
                            .children(is_renaming.then(|| {
                                let t_c = tab.clone();
                                view()
                                    .flex_row()
                                    .gap_1()
                                    .child(
                                        styled_input(tab.rename_text, tr.rename(), false, pal)
                                            .flex_1(),
                                    )
                                    .child(action_btn(
                                        tr.send_btn(),
                                        pal.primary,
                                        pal.primary_fg,
                                        None,
                                        move || {
                                            let new_name =
                                                t_rn_go.rename_text.get_untracked().trim().to_string();
                                            if !new_name.is_empty() {
                                                let new_path = join_remote_sibling(&ep_rn2, &new_name);
                                                t_rn_go.handle.rename_remote(ep_rn2.clone(), new_path);
                                                t_rn_go.renaming_path.set(None);
                                                t_rn_go
                                                    .handle
                                                    .list_files(t_rn_go.remote_path.get_untracked());
                                            }
                                        },
                                    ))
                                    .child(action_btn(
                                        tr.cancel(),
                                        pal.surface,
                                        pal.muted,
                                        Some(pal.border),
                                        move || t_c.renaming_path.set(None),
                                    ))
                            }))
                            .children(is_confirm_del.then(|| {
                                view()
                                    .flex_row()
                                    .gap_1()
                                    .child(action_btn(
                                        tr.confirm_delete(),
                                        pal.danger,
                                        rgb(0xffffff),
                                        None,
                                        move || {
                                            t_del_ok.handle.delete_remote(ep_del2.clone());
                                            t_del_ok.confirm_delete_path.set(None);
                                            t_del_ok
                                                .handle
                                                .list_files(t_del_ok.remote_path.get_untracked());
                                        },
                                    ))
                                    .child(action_btn(
                                        tr.cancel(),
                                        pal.surface,
                                        pal.muted,
                                        Some(pal.border),
                                        move || t_del_no.confirm_delete_path.set(None),
                                    ))
                            }))
                    })),
            ),
        )
        // Transfers queue footer
        .children((!transfers.is_empty()).then(|| {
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
        }))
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
