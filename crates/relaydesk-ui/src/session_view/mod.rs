mod desktop_input;
mod files_drawer;
mod files_helpers;
mod popovers;
mod terminal_panel;

use crate::icons::{Icon, icon_view};
use crate::mobile_controls::{
    MobileTouchUiState, mobile_bottom_bar, mobile_floating_expand_button,
    mobile_floating_virtual_mouse, mobile_gesture_help_sheet, mobile_more_sheet,
    mobile_shortcut_and_ime_bar, reset_mobile_input_state,
};
use crate::state::{AppState, SessionPopover, SessionTab, TerminalMode};
use crate::theme::{Palette, WEIGHT_HEADING, WEIGHT_REGULAR, action_btn, is_mobile, toolbar_btn};
use desktop_input::video_surface;
use files_drawer::{files_drawer, files_full_view};
use nsh_core::prelude::*;
use popovers::{
    connection_info_popover, desktop_shortcuts_bar, desktop_toolbar, resolution_popover,
    tunnels_popover,
};
use relaydesk_proto::SessionMode;
use std::cell::Cell;
use std::rc::Rc;
use terminal_panel::terminal_panel;

/// Complete remote session view (Desktop streaming or standalone Ctrl-only Terminal / FileTransfer).
/// Uses fine-grained NSH reactivity so `gpu_view()` (`RemoteVideoRenderer`) and
/// `nsh_base::terminal()` stay mounted across 1s FPS/RTT ticks, toasts, drawers, and popovers.
pub fn session_view(st: AppState, tab: SessionTab) -> AnyElement {
    let mobile = is_mobile();
    if tab.mode != SessionMode::Desktop {
        return standalone_session_view(st, tab, mobile).into_element();
    }
    desktop_session_view(st, tab, mobile).into_element()
}

fn standalone_session_view(st: AppState, tab: SessionTab, mobile: bool) -> impl IntoElement {
    let dark = st.dark_mode;
    let is_terminal = tab.mode == SessionMode::Terminal;
    let st_hdr = st.clone();
    let t_hdr = tab.clone();
    let st_rec = st.clone();
    let t_rec = tab.clone();
    let t_notice = tab.clone();
    let st_disc = st.clone();
    let t_disc = tab.clone();

    view()
        .flex_1()
        .bg(move || Palette::for_dark(dark.get()).canvas_bg)
        // Compact standalone header (zero video / codec / shortcut controls)
        .child(dynamic(move || {
            let pal = Palette::for_dark(st_hdr.dark_mode.get());
            let tr = st_hdr.tr();
            let title = t_hdr.title.get();
            let connected = t_hdr.connected.get();
            let rtt = t_hdr.rtt_ms.get();
            let pill_color = if !connected {
                rgb(0x94a3b8)
            } else if rtt <= 40 {
                rgb(0x22c55e)
            } else if rtt <= 120 {
                rgb(0xf59e0b)
            } else {
                rgb(0xef4444)
            };
            let st_back = st_hdr.clone();
            let st_d = st_hdr.clone();
            let disc_id = t_hdr.id;
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2()
                .px(px(10.0))
                .when(mobile, |v| v.pt_safe_area_plus(px(7.0)).pb(px(7.0)))
                .when(!mobile, |v| v.py(px(7.0)))
                .bg(pal.toolbar_bg)
                .border_b_1()
                .border_color(pal.toolbar_border)
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .children(mobile.then(|| {
                            toolbar_btn(tr.tab_devices(), false, false, move || {
                                dismiss_keyboard();
                                st_back.active_tab.set(None);
                            })
                        }))
                        .child(icon_view(
                            if is_terminal {
                                Icon::Terminal
                            } else {
                                Icon::Folder
                            },
                            15.0,
                            rgb(0x93c5fd),
                        ))
                        .child(
                            text(title)
                                .text_size(px(13.0))
                                .font_weight(WEIGHT_HEADING)
                                .text_color(rgb(0xf8fafc)),
                        )
                        .children((!mobile).then(|| {
                            text(if is_terminal {
                                tr.standalone_mode_terminal()
                            } else {
                                tr.standalone_mode_files()
                            })
                            .text_size(px(11.5))
                            .text_color(rgb(0x94a3b8))
                        }))
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .px(px(8.0))
                                .h(px(24.0))
                                .rounded(px(999.0))
                                .bg(rgb(0x243044))
                                .child(view().size(px(7.0)).rounded(px(999.0)).bg(pill_color))
                                .child(
                                    text(if connected {
                                        format!("{rtt}ms")
                                    } else {
                                        tr.connecting().to_string()
                                    })
                                    .text_size(px(11.5))
                                    .text_color(rgb(0xe2e8f0)),
                                ),
                        ),
                )
                .child(toolbar_btn(tr.viewer_disconnect(), false, true, move || {
                    if mobile {
                        dismiss_keyboard();
                    }
                    st_d.close_session(disc_id);
                }))
        }))
        // Reconnecting banner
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
        // Session notice bar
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
                            .child(icon_view(Icon::Close, 13.0, rgb(0xe0f2fe))),
                    )
            })
        }))
        // Full-area Terminal or FileTransfer workspace + Disconnected overlay
        .child(
            view()
                .flex_1()
                .relative()
                .overflow_hidden()
                .child(if is_terminal {
                    terminal_panel(st.clone(), tab.clone(), mobile).into_element()
                } else {
                    files_full_view(st.clone(), tab.clone(), mobile)
                })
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
                                    .child(text(reason).text_size(px(13.5)).text_color(pal.fg))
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
}

fn desktop_session_view(st: AppState, tab: SessionTab, mobile: bool) -> impl IntoElement {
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
                && !tab.files.show_files.get_untracked()
                && tab.term.terminal_mode.get_untracked() != TerminalMode::Full,
        ));
        effect(move || {
            let interactive = st_mt.active_tab.get() == Some(t_mt.id)
                && !st_mt.settings_open.get()
                && !t_mt.files.show_files.get()
                && t_mt.term.terminal_mode.get() != TerminalMode::Full;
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
                if t_kb.mobile.mobile_input_active.get_untracked() {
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
                    && t_mtop_cond.term.terminal_mode.get() != TerminalMode::Full
                    && t_mtop_cond.mobile.mobile_input_active.get()
            },
            move || mobile_shortcut_and_ime_bar(st_mtop.clone(), t_mtop.clone()),
        ))
        // 4. Reconnecting banner (adds top safe-area on mobile when top shortcut bar is hidden)
        .child(dynamic(move || {
            let tr = st_rec.tr();
            let t = t_rec.clone();
            let top_bar_shown = t.mobile.mobile_input_active.get();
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
                t.mobile.mobile_input_active.get() || t.reconnecting.get().is_some();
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
                    if mobile && t_kb_pad.mobile.mobile_input_active.get() {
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
                                    move || t_vid_cond.term.terminal_mode.get() == TerminalMode::Full,
                                    |s| s.hidden(),
                                )
                                .accessibility_elements_hidden(move || {
                                    t_vid_cond.term.terminal_mode.get() == TerminalMode::Full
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
                            move || t_term_cond.term.terminal_mode.get() != TerminalMode::Closed,
                            move || terminal_panel(st_term.clone(), t_term.clone(), mobile),
                        ))
                        // Mobile floating virtual mouse wheel (`^ / ≡ / v`) & optional L/R buttons
                        .child(when(
                            move || {
                                mobile
                                    && (t_mvm_cond.mobile.mobile_show_virtual_mouse.get()
                                        || t_mvm_cond.mobile.mobile_show_lr_buttons.get())
                                    && t_mvm_cond.term.terminal_mode.get() != TerminalMode::Full
                                    && !t_mvm_cond.files.show_files.get()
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
                                    && !t_mexp_cond.mobile.mobile_toolbar_expanded.get()
                                    && !t_mexp_cond.mobile.mobile_input_active.get()
                                    && t_mexp_cond.term.terminal_mode.get() != TerminalMode::Full
                                    && !t_mexp_cond.files.show_files.get()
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
                            && t_mhelp_cond.popover_is(SessionPopover::MobileGestureHelp)
                            && t_mhelp_cond.term.terminal_mode.get() != TerminalMode::Full
                            && !t_mhelp_cond.files.show_files.get()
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
                            && t_mmore_cond.popover_is(SessionPopover::MobileMore)
                            && t_mmore_cond.term.terminal_mode.get() != TerminalMode::Full
                            && !t_mmore_cond.files.show_files.get()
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
                            && t_mbot_cond.mobile.mobile_toolbar_expanded.get()
                            && !t_mbot_cond.mobile.mobile_input_active.get()
                            && t_mbot_cond.term.terminal_mode.get() != TerminalMode::Full
                            && !t_mbot_cond.files.show_files.get()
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
                // Connection details popover (shell mounts once so copy feedback survives 1s FPS/RTT ticks)
                .child(when(
                    move || {
                        t_info_cond.popover_is(SessionPopover::ConnInfo)
                            && (!mobile
                                || (!t_info_cond.files.show_files.get()
                                    && t_info_cond.term.terminal_mode.get() != TerminalMode::Full
                                    && t_info_cond.disconnected.get().is_none()))
                    },
                    move || connection_info_popover(st_info.clone(), t_info.clone(), mobile),
                ))
                // Resolution picker popover
                .child(when(
                    move || {
                        t_res_cond.popover_is(SessionPopover::Resolution)
                            && (!mobile
                                || (!t_res_cond.files.show_files.get()
                                    && t_res_cond.term.terminal_mode.get() != TerminalMode::Full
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
                    move || !mobile && t_tun_cond.popover_is(SessionPopover::Tunnels),
                    move || tunnels_popover(st_tun.clone(), t_tun.clone(), mobile),
                ))
                // Remote Files Drawer (mkdir input mounted ONCE; entries & transfers update locally)
                .child(when(
                    move || t_files_cond.files.show_files.get(),
                    move || files_drawer(st_files.clone(), t_files.clone(), mobile),
                )),
        )
}
