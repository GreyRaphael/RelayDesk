use crate::icons::{Icon, icon_view};
use crate::state::{AppState, SessionPopover, SessionTab, TerminalMode};
use crate::theme::{
    Palette, WEIGHT_HEADING, WEIGHT_REGULAR, action_btn, icon_btn, styled_input, tip, toolbar_btn,
    toolbar_icon_btn, toolbar_square_icon_btn,
};
use crate::video_renderer::{ScaleMode, choose_best_resolution, viewer_physical_display_size};
use nsh_core::prelude::*;
use relaydesk_proto::{ControlMsg, UnifiedKeyCode};
use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

pub(super) fn desktop_toolbar(st: AppState, tab: SessionTab, pal: Palette) -> impl IntoElement {
    let tr = st.tr();
    let title = tab.title.get();
    let (rw, rh) = tab.remote_size.get();
    let displays = tab.displays.get();
    let active_disp = tab.active_display.get();
    let display_open = tab.popover_is(SessionPopover::Resolution);
    let term_open = tab.term.terminal_mode.get() != TerminalMode::Closed;
    let files_open = tab.files.show_files.get();
    let tunnels_open = tab.popover_is(SessionPopover::Tunnels);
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
                            t_press.toggle_popover(SessionPopover::ConnInfo);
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
                        t_disp.toggle_popover(SessionPopover::Resolution);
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
                        t_tun.toggle_popover(SessionPopover::Tunnels);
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
            .tooltip(tip(tr.tip_grab_system_keys()))
        }))
}

#[derive(Debug, Clone)]
struct ConnectionDetailsSnapshot {
    app_version: &'static str,
    client_os: &'static str,
    device_title: String,
    remote_os: String,
    transport: Option<relaydesk_core::transport::TransportKind>,
    video_codec: Option<relaydesk_core::codec::VideoCodec>,
    codec_fallback: Option<String>,
    decoder: String,
    quality: relaydesk_core::viewer::QualityPreset,
    width: u32,
    height: u32,
    display_index: u32,
    display_count: usize,
    fps: f32,
    rtt_ms: u64,
    kbps: u32,
}

fn current_client_os_label() -> &'static str {
    match os() {
        nsh_core::element::Os::Android => "Android",
        nsh_core::element::Os::Ios => "iOS",
        nsh_core::element::Os::Windows => "Windows",
        nsh_core::element::Os::MacOs => "macOS",
        nsh_core::element::Os::Linux => "Linux",
        _ => "Unknown",
    }
}

fn format_connection_details_report(
    snap: &ConnectionDetailsSnapshot,
    tr: crate::i18n::Tr,
) -> String {
    let mut lines = Vec::with_capacity(8);
    lines.push(format!(
        "RelayDesk v{} ({})",
        snap.app_version, snap.client_os
    ));
    if !snap.device_title.trim().is_empty() {
        let dev = if snap.remote_os.trim().is_empty() {
            snap.device_title.clone()
        } else {
            format!("{} ({})", snap.device_title, tr.format_os(&snap.remote_os))
        };
        lines.push(format!("{}: {dev}", tr.conn_device()));
    }
    lines.push(format!(
        "{}: {}",
        tr.conn_transport(),
        tr.transport_label(snap.transport)
    ));
    let video_codec = snap
        .video_codec
        .map(relaydesk_core::codec::VideoCodec::label)
        .unwrap_or("-");
    lines.push(format!("{}: {video_codec}", tr.conn_video_codec()));
    if let Some(fb) = snap
        .codec_fallback
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("{}: {fb}", tr.conn_codec_fallback()));
    }
    let decoder = if snap.decoder.trim().is_empty() {
        "-"
    } else {
        snap.decoder.trim()
    };
    lines.push(format!("{}: {decoder}", tr.conn_decoder()));
    lines.push(format!(
        "{}: {}",
        tr.conn_quality(),
        tr.quality_short(snap.quality)
    ));
    let res = if snap.display_count > 1 {
        format!(
            "{}x{} ({}/{})",
            snap.width,
            snap.height,
            snap.display_index + 1,
            snap.display_count
        )
    } else {
        format!("{}x{}", snap.width, snap.height)
    };
    lines.push(format!("{}: {res}", tr.conn_resolution()));
    lines.push(format!(
        "{}: {:.1} fps / {} ms",
        tr.conn_fps_rtt(),
        snap.fps,
        snap.rtt_ms
    ));
    lines.push(format!("{}: {} kbps", tr.conn_bitrate(), snap.kbps));
    lines.join("\n")
}

pub(super) fn connection_info_popover(
    st: AppState,
    tab: SessionTab,
    mobile: bool,
) -> impl IntoElement {
    let dark = st.dark_mode;
    let lang = st.language;
    let popover_owner = Owner::current();
    let copied = signal(false);
    let copied_gen = Rc::new(Cell::new(0u64));

    let t_hdr = tab.clone();
    let t_body = tab.clone();
    let t_copy = tab.clone();
    let st_copy = st.clone();
    let copy_gen = Rc::clone(&copied_gen);

    let card = view()
        .when(!mobile, |v| v.w(px(308.0)))
        .when(mobile, |v| v.w_full())
        .p(px(14.0))
        .rounded(px(14.0))
        .bg(move || Palette::for_dark(dark.get()).surface)
        .border_1()
        .border_color(move || Palette::for_dark(dark.get()).border)
        .shadow_xl()
        .gap_2()
        .child(dynamic(move || {
            let pal = Palette::for_dark(dark.get());
            let tr = crate::i18n::Tr(lang.get());
            let t_close = t_hdr.clone();
            popover_header(tr.conn_info_title(), pal, move || {
                t_close.close_popover(SessionPopover::ConnInfo);
            })
        }))
        .child(dynamic(move || {
            let pal = Palette::for_dark(dark.get());
            let tr = crate::i18n::Tr(lang.get());
            let (rw, rh) = t_body.remote_size.get();
            let video_codec = t_body
                .video_codec
                .get()
                .map(relaydesk_core::codec::VideoCodec::label)
                .unwrap_or("-")
                .to_string();
            let decoder_raw = t_body.decoder_backend.get();
            let decoder = if decoder_raw.trim().is_empty() {
                "-".to_string()
            } else {
                decoder_raw
            };
            let fallback_row = t_body
                .codec_fallback_reason
                .get()
                .filter(|s| !s.trim().is_empty());
            view()
                .gap(px(6.0))
                .child(kv_row(
                    tr.conn_transport(),
                    tr.transport_label(t_body.transport.get()).to_string(),
                    pal,
                ))
                .child(kv_row(tr.conn_video_codec(), video_codec, pal))
                .children(fallback_row.map(|fb| kv_row(tr.conn_codec_fallback(), fb, pal)))
                .child(kv_row(tr.conn_decoder(), decoder, pal))
                .child(kv_row(
                    tr.conn_quality(),
                    tr.quality_short(t_body.quality_preset.get()).to_string(),
                    pal,
                ))
                .child(kv_row(tr.conn_resolution(), format!("{rw}×{rh}"), pal))
                .child(kv_row(
                    tr.conn_fps_rtt(),
                    format!("{:.1} fps / {} ms", t_body.fps.get(), t_body.rtt_ms.get()),
                    pal,
                ))
                .child(kv_row(
                    tr.conn_bitrate(),
                    format!("{} kbps", t_body.kbps.get()),
                    pal,
                ))
        }))
        .child(
            view()
                .w_full()
                .h(px(1.0))
                .my(px(2.0))
                .bg(move || Palette::for_dark(dark.get()).border),
        )
        .child(dynamic(move || {
            let pal = Palette::for_dark(dark.get());
            let tr = crate::i18n::Tr(lang.get());
            let is_copied = copied.get();
            let t_c = t_copy.clone();
            let st_c = st_copy.clone();
            let gen_c = Rc::clone(&copy_gen);
            view()
                .test_id("conn-info-copy-btn")
                .w_full()
                .h(px(if mobile { 36.0 } else { 32.0 }))
                .px(px(12.0))
                .rounded(px(9.0))
                .bg(if is_copied {
                    pal.badge_bg
                } else {
                    pal.surface_alt
                })
                .border_1()
                .border_color(if is_copied { pal.success } else { pal.border })
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .cursor(Cursor::Pointer)
                .hover(move |s| s.bg(pal.hover_surface))
                .active(|s| s.opacity(0.75))
                .role(AccessibilityRole::Button)
                .on_press(move |_: &PressEvent| {
                    let tr_now = crate::i18n::Tr(st_c.language.get_untracked());
                    let (w, h) = t_c.remote_size.get_untracked();
                    let snap = ConnectionDetailsSnapshot {
                        app_version: env!("CARGO_PKG_VERSION"),
                        client_os: current_client_os_label(),
                        device_title: t_c.title.get_untracked(),
                        remote_os: t_c.remote_os.get_untracked(),
                        transport: t_c.transport.get_untracked(),
                        video_codec: t_c.video_codec.get_untracked(),
                        codec_fallback: t_c.codec_fallback_reason.get_untracked(),
                        decoder: t_c.decoder_backend.get_untracked(),
                        quality: t_c.quality_preset.get_untracked(),
                        width: w,
                        height: h,
                        display_index: t_c.active_display.get_untracked(),
                        display_count: t_c.displays.get_untracked().len(),
                        fps: t_c.fps.get_untracked(),
                        rtt_ms: t_c.rtt_ms.get_untracked(),
                        kbps: t_c.kbps.get_untracked(),
                    };
                    let report = format_connection_details_report(&snap, tr_now);
                    drop(set_clipboard_text(report));
                    st_c.show_toast(tr_now.copied());

                    let next = gen_c.get().wrapping_add(1);
                    gen_c.set(next);
                    copied.set(true);
                    let gen_reset = Rc::clone(&gen_c);
                    popover_owner.run(|| {
                        set_timeout(Duration::from_millis(1800), move || {
                            if popover_owner.is_live() && gen_reset.get() == next {
                                copied.set(false);
                            }
                        });
                    });
                })
                .child(icon_view(
                    if is_copied { Icon::Check } else { Icon::Copy },
                    14.0,
                    if is_copied { pal.success } else { pal.muted },
                ))
                .child(
                    text(if is_copied {
                        tr.copied()
                    } else {
                        tr.conn_copy_details()
                    })
                    .text_size(px(12.5))
                    .font_weight(WEIGHT_REGULAR)
                    .text_color(if is_copied { pal.success } else { pal.fg }),
                )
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
        .when(!mobile, |v| v.top(px(8.0)).left(px(12.0)))
        .child(card)
}

pub(super) fn resolution_popover(
    tab: SessionTab,
    tr: crate::i18n::Tr,
    pal: Palette,
    mobile: bool,
) -> impl IntoElement {
    let modes = tab.modes.get();
    let displays = tab.displays.get();
    let active_disp = tab.active_display.get();
    let (cur_w, cur_h) = tab.remote_size.get();
    let is_headless = tab.is_headless.get();
    let init_res = tab.initial_res.get();
    let cur_scale = tab.scale_mode.get();
    let (cw, ch) = tab.canvas_bounds.get();
    let (local_w, local_h) = viewer_physical_display_size((cw, ch));
    let best_match = choose_best_resolution(&modes, local_w, local_h);

    let t_close = tab.clone();
    let t_match = tab.clone();
    let t_restore = tab.clone();
    let t_fit = tab.clone();
    let t_orig = tab.clone();

    let card = scroll()
        .when(!mobile, |v| v.w(px(310.0)).max_h(px(480.0)))
        .when(mobile, |v| v.w_full().max_h_full())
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
                t_close.close_popover(SessionPopover::Resolution);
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
                            t_d.close_popover(SessionPopover::Resolution);
                        },
                    )
                }))
        }))
        // Desktop-only Scale controls
        .children((!mobile).then(|| {
            view()
                .gap_2()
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
                            t_match.close_popover(SessionPopover::Resolution);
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
                            t_restore.close_popover(SessionPopover::Resolution);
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
                                    t_m.close_popover(SessionPopover::Resolution);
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
            popover_header(tr.tunnels_title(), pal, move || {
                t.close_popover(SessionPopover::Tunnels)
            })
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
                .select_text()
                .text_size(px(12.0))
                .font_weight(WEIGHT_REGULAR)
                .text_color(pal.fg),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::Tr;
    use relaydesk_core::{
        config::UiLanguage, transport::TransportKind, viewer::QualityPreset,
    };

    #[test]
    fn formats_connection_details_report_for_debug_copy() {
        let snap = ConnectionDetailsSnapshot {
            app_version: "0.6.27",
            client_os: "Android",
            device_title: "YSP-HLW-29410".to_string(),
            remote_os: "windows".to_string(),
            transport: Some(TransportKind::RelayWss),
            video_codec: Some(relaydesk_core::codec::VideoCodec::H265),
            codec_fallback: None,
            decoder: "HW: MediaCodec".to_string(),
            quality: QualityPreset::AutoAbr,
            width: 1920,
            height: 1080,
            display_index: 1,
            display_count: 2,
            fps: 28.5,
            rtt_ms: 20,
            kbps: 850,
        };

        let zh = format_connection_details_report(&snap, Tr(UiLanguage::Zh));
        assert!(zh.contains("RelayDesk v0.6.27 (Android)"));
        assert!(zh.contains("目标设备: YSP-HLW-29410 (Windows)"));
        assert!(zh.contains("传输通道: WSS 中继"));
        assert!(zh.contains("视频编码: H.265"));
        assert!(!zh.contains("编码回退:"));
        assert!(zh.contains("解码后端: HW: MediaCodec"));
        assert!(zh.contains("画质模式: 自动"));
        assert!(zh.contains("画面分辨率: 1920x1080 (2/2)"));
        assert!(zh.contains("帧率 / 延迟: 28.5 fps / 20 ms"));
        assert!(zh.contains("实时码率: 850 kbps"));

        let en = format_connection_details_report(&snap, Tr(UiLanguage::En));
        assert!(en.contains("Device: YSP-HLW-29410 (Windows)"));
        assert!(en.contains("Transport: WSS Relay"));
        assert!(en.contains("Video Codec: H.265"));
        assert!(!en.contains("Codec Fallback:"));
        assert!(en.contains("Decoder: HW: MediaCodec"));
        assert!(en.contains("Quality: Auto"));
        assert!(en.contains("Resolution: 1920x1080 (2/2)"));
        assert!(en.contains("FPS / Latency: 28.5 fps / 20 ms"));
        assert!(en.contains("Bitrate: 850 kbps"));

        let fb_snap = ConnectionDetailsSnapshot {
            video_codec: Some(relaydesk_core::codec::VideoCodec::H264),
            codec_fallback: Some("H.265 -> H.264 (decode error)".to_string()),
            ..snap
        };
        assert!(
            format_connection_details_report(&fb_snap, Tr(UiLanguage::Zh))
                .contains("编码回退: H.265 -> H.264 (decode error)")
        );
        assert!(
            format_connection_details_report(&fb_snap, Tr(UiLanguage::En))
                .contains("Codec Fallback: H.265 -> H.264 (decode error)")
        );
    }

    #[test]
    fn headless_connection_info_copy_button_copies_and_flashes_feedback() {
        use nsh_core::element::Os;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;

        let _guard = crate::tests::test_config_lock();
        let dir = crate::tests::reset_isolated_test_config_dir("conn-info-copy");

        #[component]
        fn ConnInfoHarness() -> impl IntoElement {
            let st = AppState::init();
            st.connect_lan("127.0.0.1".into(), 1, "123456".into(), None);
            let tab = st.sessions.get_untracked()[0].clone();
            tab.transport.set(Some(TransportKind::RelayWss));
            tab.video_codec.set(Some(relaydesk_core::codec::VideoCodec::H265));
            tab.decoder_backend.set("HW: MediaCodec".to_string());
            tab.remote_size.set((1920, 1080));
            tab.fps.set(8.0);
            tab.rtt_ms.set(30);
            tab.kbps.set(400);
            tab.active_popover.set(Some(SessionPopover::ConnInfo));
            crate::root_shell(st)
        }

        let mut cfg = EngineConfig::new(nsh_testing::windowed_root::<ConnInfoHarness>());
        cfg.environment.os = Os::Android;
        let mut app = Headless::start(cfg).expect("headless starts");
        app.wait_for("连接详情").expect("conn info visible");
        app.wait_for("H.265").expect("video codec visible");
        app.wait_for("HW: MediaCodec").expect("decoder visible");
        app.wait_for("复制连接详情").expect("copy button visible");

        app.press("id:conn-info-copy-btn")
            .expect("clicks copy connection details");
        app.wait_for("已复制")
            .expect("shows copied feedback after pressing copy");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
