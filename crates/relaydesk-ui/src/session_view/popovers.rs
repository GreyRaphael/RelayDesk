use crate::icons::{Icon, icon_view};
use crate::state::{AppState, SessionTab, TerminalMode};
use crate::theme::{
    Palette, WEIGHT_HEADING, WEIGHT_REGULAR, action_btn, icon_btn, styled_input, tip, toolbar_btn,
    toolbar_icon_btn, toolbar_square_icon_btn,
};
use crate::video_renderer::{ScaleMode, choose_best_resolution, viewer_physical_display_size};
use nsh_core::prelude::*;
use relaydesk_proto::{ControlMsg, UnifiedKeyCode};

pub(super) fn desktop_toolbar(st: AppState, tab: SessionTab, pal: Palette) -> impl IntoElement {
    let tr = st.tr();
    let title = tab.title.get();
    let (rw, rh) = tab.remote_size.get();
    let displays = tab.displays.get();
    let active_disp = tab.active_display.get();
    let display_open = tab.show_res_menu.get();
    let term_open = tab.term.terminal_mode.get() != TerminalMode::Closed;
    let files_open = tab.files.show_files.get();
    let tunnels_open = tab.show_tunnels.get();
    let shortcuts_open = tab.show_shortcuts.get();
    let is_full = tab.fullscreen.get();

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
                .child(dynamic(move || {
                    let rtt = t_info.rtt_ms.get();
                    let fps = t_info.fps.get();
                    let connected = t_info.connected.get();
                    let pill_color = if !connected {
                        rgb(0x94a3b8)
                    } else if rtt <= 40 {
                        rgb(0x22c55e)
                    } else if rtt <= 120 {
                        rgb(0xf59e0b)
                    } else {
                        rgb(0xef4444)
                    };
                    let t_press = t_info.clone();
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
                            t_press.show_conn_info.update(|v| *v = !*v);
                            t_press.show_res_menu.set(false);
                            t_press.show_tunnels.set(false);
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
                        )
                }))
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
                .child(dynamic({
                    let t_files_btn = t_files.clone();
                    let lang_btn = st.language;
                    move || {
                        let active_xfers = t_files_btn.active_transfer_count();
                        let tr_btn = crate::i18n::Tr(lang_btn.get());
                        let t_click = t_files_btn.clone();
                        toolbar_icon_btn(
                            Icon::Folder,
                            if active_xfers > 0 {
                                format!("{} ({active_xfers})", tr_btn.viewer_files())
                            } else {
                                tr_btn.viewer_files().to_string()
                            },
                            files_open,
                            false,
                            move || {
                                let opening = !t_click.files.show_files.get_untracked();
                                t_click.files.show_files.set(opening);
                                if opening
                                    && t_click.files.remote_entries.get_untracked().is_empty()
                                {
                                    t_click.files.files_loading.set(true);
                                    t_click
                                        .handle
                                        .list_files(t_click.files.remote_path.get_untracked());
                                }
                            },
                        )
                    }
                }))
                .child(toolbar_icon_btn(
                    Icon::Terminal,
                    tr.viewer_terminal(),
                    term_open,
                    false,
                    move || {
                        let next = if t_term.term.terminal_mode.get_untracked() == TerminalMode::Closed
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

pub(super) fn desktop_shortcuts_bar(st: AppState, tab: SessionTab, pal: Palette) -> impl IntoElement {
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

pub(super) fn connection_info_popover(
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

pub(super) fn resolution_popover(
    tab: SessionTab,
    tr: crate::i18n::Tr,
    pal: Palette,
    mobile: bool,
) -> impl IntoElement {
    use relaydesk_core::viewer::QualityPreset;
    let modes = tab.modes.get();
    let displays = tab.displays.get();
    let active_disp = tab.active_display.get();
    let (cur_w, cur_h) = tab.remote_size.get();
    let is_headless = tab.is_headless.get();
    let init_res = tab.initial_res.get();
    let cur_preset = tab.quality_preset.get();
    let cur_scale = tab.scale_mode.get();
    let (cw, ch) = tab.canvas_bounds.get();
    let (local_w, local_h) = viewer_physical_display_size((cw, ch));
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

    let card = scroll()
        .when(!mobile, |v| v.w(px(310.0)))
        .when(mobile, |v| v.w_full())
        .max_h(px(480.0))
        .max_h_full()
        .p(px(14.0))
        .rounded(px(12.0))
        .bg(pal.surface)
        .border_1()
        .border_color(pal.border)
        .shadow_xl()
        .child(
            view()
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
        // Mobile multi-monitor selector (desktop shows monitor pills on top toolbar)
        .children((mobile && displays.len() > 1).then(|| {
            view()
                .flex_row()
                .flex_wrap()
                .gap_2()
                .children(displays.iter().map(|d| {
                    let idx = d.index;
                    let is_active = idx == active_disp;
                    let t_d = tab.clone();
                    action_btn(
                        tr.monitor_label(idx),
                        if is_active {
                            pal.primary
                        } else {
                            pal.surface_alt
                        },
                        if is_active { pal.primary_fg } else { pal.fg },
                        (!is_active).then_some(pal.border),
                        move || {
                            t_d.active_display.set(idx);
                            t_d.handle.select_display(idx);
                            t_d.show_res_menu.set(false);
                        },
                    )
                }))
        }))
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
        }))
        );

    view()
        .absolute()
        .when(mobile, |v| {
            v.top_0()
                .bottom_0()
                .left(px(12.0))
                .right(px(12.0))
                .pt_safe_area_plus(px(8.0))
                .pb_safe_area_plus(px(8.0))
                .pointer_events(PointerEvents::BoxNone)
        })
        .when(!mobile, |v| v.top(px(8.0)).right(px(12.0)))
        .child(card)
}

pub(super) fn tunnels_popover(st: AppState, tab: SessionTab, mobile: bool) -> impl IntoElement {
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

pub(super) fn popover_header(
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
