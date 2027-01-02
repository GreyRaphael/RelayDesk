use crate::icons::{Icon, icon_view};
use crate::state::AppState;
use crate::theme::{
    ADAPTIVE_HOVER_SURFACE, Palette, WEIGHT_HEADING, action_btn, badge, icon_btn, is_mobile,
    labeled_field, styled_input, tip, toggle_row,
};
use nsh_core::{geometry::Percentage, prelude::*};

const APP_VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));
const APP_AUTHOR: &str = "GreyRaphael";
const REPO_URL: &str = "https://github.com/GreyRaphael/RelayDesk";

/// Slide-over Settings drawer (responsive width on mobile; hides host/service/VDD sections on Android).
/// Inputs stay statically mounted while open so theme/language/status updates never drop focus.
pub fn settings_drawer(st: AppState) -> impl IntoElement {
    let open_sig = st.settings_open;
    when(move || open_sig.get(), move || settings_sheet(st.clone()))
}

fn settings_sheet(st: AppState) -> impl IntoElement {
    let mobile = is_mobile();
    let dark = st.dark_mode;
    let lang = st.language;
    let host_capable = st.is_host_capable();

    let st_close_bg = st.clone();
    let st_close_btn = st.clone();
    let st_name_submit = st.clone();
    let st_privacy = st.clone();
    let st_host_enc = st.clone();
    let st_server = st.clone();
    let st_video = st.clone();
    let st_win = st.clone();
    let st_about = st.clone();
    let cfg_path_sig = st.config_path;
    let close_ref = element_ref();

    if !mobile && (st.bridge.supports_windows_service() || st.bridge.supports_windows_vdd()) {
        st.refresh_windows_admin_status();
    }

    // On desktop, bind Escape globally while the sheet is mounted, handle Escape from inputs
    // (after IME cancellation), and focus the Close button on open so keyboard focus leaves any
    // underlying canvas immediately (even on Linux GTK where clicking buttons skips canvas blur).
    if !mobile {
        let st_esc_key = st.clone();
        nsh_core::element::on_key("escape", move |_| {
            st_esc_key.close_settings();
        });
        let st_focus = st.clone();
        st.app_owner.run(|| {
            spawn(async move {
                next_frame().await;
                if st_focus.settings_open.get_untracked() {
                    close_ref.focus();
                }
            });
        });
    }

    let st_esc_down = st.clone();
    let st_esc_inp = st.clone();
    let esc_input = move |inp: Input| {
        let s = st_esc_inp.clone();
        inp.on_key_press(move |k: &str| {
            if k == "Escape" {
                s.close_settings();
            }
        })
    };

    // Full-screen dimmed backdrop + right-aligned scrollable sheet (every setting auto-applies!)
    view()
        .absolute()
        .inset_0()
        .flex_row()
        .justify_end()
        .bg(rgba(0x00000077))
        .on_key_down(move |ev: &KeyEvent| {
            if ev.key.as_ref() == "Escape" && !ev.is_composing {
                st_esc_down.close_settings();
            }
        })
        .child(
            view()
                .flex_1()
                .on_press(move |_: &PressEvent| st_close_bg.close_settings()),
        )
        .child(
            view()
                .w(if mobile {
                    DefiniteLength::Fraction(Percentage(0.92))
                } else {
                    px(420.0).into()
                })
                .h_full()
                .bg(move || Palette::for_dark(dark.get()).surface)
                .border_l_1()
                .border_color(move || Palette::for_dark(dark.get()).border)
                .shadow_2xl()
                // Drawer header
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .px(px(16.0))
                        .when(mobile, |v| v.pt_safe_area_plus(px(10.0)).pb(px(12.0)))
                        .when(!mobile, |v| v.py(px(14.0)))
                        .border_b_1()
                        .border_color(move || Palette::for_dark(dark.get()).border)
                        .child(
                            text(move || crate::i18n::Tr(lang.get()).settings_title())
                                .text_size(px(16.0))
                                .font_weight(WEIGHT_HEADING)
                                .text_color(move || Palette::for_dark(dark.get()).fg),
                        )
                        .child(
                            view()
                                .element_ref(&close_ref)
                                .size(px(30.0))
                                .rounded(px(8.0))
                                .items_center()
                                .justify_center()
                                .cursor(Cursor::Pointer)
                                .hover(|s| s.bg(ADAPTIVE_HOVER_SURFACE))
                                .active(|s| s.opacity(0.6))
                                .tooltip(tip(move || crate::i18n::Tr(lang.get()).close()))
                                .role(AccessibilityRole::Button)
                                .label(move || crate::i18n::Tr(lang.get()).close())
                                .on_press(move |_: &PressEvent| {
                                    st_close_btn.close_settings();
                                })
                                .child(icon_view(Icon::Close, 16.0, move || {
                                    Palette::for_dark(dark.get()).fg
                                })),
                        ),
                )
                // Scrollable settings body
                .child(
                    scroll().flex_1().child(
                        view()
                            .p(px(16.0))
                            .when(mobile, |v| v.pb_safe_area_plus(px(20.0)))
                            .gap_5()
                            // Section 1: Desktop-only Device & Access Security
                            .children(host_capable.then(|| {
                                settings_group(
                                    move || crate::i18n::Tr(lang.get()).group_device(),
                                    view()
                                        .gap_3()
                                        .child(
                                            view()
                                                .gap_1()
                                                .child(labeled_field(
                                                    move || {
                                                        crate::i18n::Tr(lang.get())
                                                            .device_name_label()
                                                    },
                                                    esc_input(
                                                        styled_input(
                                                            st.device_name_input,
                                                            move || {
                                                                crate::i18n::Tr(lang.get())
                                                                    .device_name_placeholder()
                                                                    .to_string()
                                                            },
                                                            false,
                                                            dark,
                                                        )
                                                        .on_submit(move |_: &str| {
                                                            st_name_submit
                                                                .commit_device_name(true);
                                                        }),
                                                    ),
                                                    dark,
                                                ))
                                                .child(
                                                    text(move || {
                                                        crate::i18n::Tr(lang.get())
                                                            .device_name_autosave_hint()
                                                    })
                                                    .text_size(px(11.0))
                                                    .text_color(move || {
                                                        Palette::for_dark(dark.get()).muted
                                                    }),
                                                ),
                                        )
                                        .child(dynamic(move || {
                                            let pal = Palette::for_dark(st_privacy.dark_mode.get());
                                            let tr = st_privacy.tr();
                                            let cfg = st_privacy.get_config();
                                            let st_p = st_privacy.clone();
                                            toggle_row(
                                                tr.privacy_blackout_label(),
                                                Some(tr.privacy_blackout_desc().into()),
                                                cfg.privacy_blackout,
                                                pal,
                                                move |next| {
                                                    st_p.update_config(|c| {
                                                        c.privacy_blackout = next;
                                                    });
                                                    st_p.save_config();
                                                    st_p.reload_running_host();
                                                },
                                            )
                                        }))
                                        .child(dynamic(move || {
                                            use relaydesk_core::codec::{
                                                HostEncodeMode, probe_local_capabilities,
                                            };
                                            let pal = Palette::for_dark(st_host_enc.dark_mode.get());
                                            let tr = st_host_enc.tr();
                                            let cfg = st_host_enc.get_config();
                                            let cur_mode = cfg.host_encode_mode;
                                            let modes = [
                                                HostEncodeMode::Auto,
                                                HostEncodeMode::H264Only,
                                                HostEncodeMode::SoftwareOnly,
                                            ];
                                            let caps = probe_local_capabilities();
                                            let status = caps
                                                .encode
                                                .as_ref()
                                                .map(|e| tr.host_encode_status(cur_mode, e));
                                            view()
                                                .gap_2()
                                                .py(px(4.0))
                                                .child(
                                                    view()
                                                        .flex_row()
                                                        .flex_wrap()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap_2()
                                                        .child(
                                                            text(tr.host_encode_label())
                                                                .text_size(px(13.0))
                                                                .text_color(pal.fg),
                                                        )
                                                        .child(
                                                            text(tr.host_encode_detail(cur_mode))
                                                                .text_size(px(11.5))
                                                                .text_color(pal.muted),
                                                        ),
                                                )
                                                .child(
                                                    view().flex_row().gap_1().children(
                                                        modes.into_iter().map(|m| {
                                                            let active = m == cur_mode;
                                                            let st_m = st_host_enc.clone();
                                                            action_btn(
                                                                tr.host_encode_short(m),
                                                                if active {
                                                                    pal.primary
                                                                } else {
                                                                    pal.surface_alt
                                                                },
                                                                if active {
                                                                    pal.primary_fg
                                                                } else {
                                                                    pal.fg
                                                                },
                                                                (!active).then_some(pal.border),
                                                                move || st_m.set_host_encode_mode(m),
                                                            )
                                                            .flex_1()
                                                        }),
                                                    ),
                                                )
                                                .children(status.map(|(msg, tone)| {
                                                    capability_note(msg, tone, pal)
                                                }))
                                        })),
                                    dark,
                                )
                            }))
                            // Section 2: Relay Server & Account (configured on Login screen; no Save button needed)
                            .child(dynamic(move || {
                                let pal = Palette::for_dark(st_server.dark_mode.get());
                                let tr = st_server.tr();
                                let cfg = st_server.get_config();
                                let signed_in = cfg.auth_token.is_some();
                                let st_switch = st_server.clone();
                                let st_signout = st_server.clone();
                                let st_signin = st_server.clone();

                                let mut net_parts = Vec::new();
                                if let Some(p) = cfg.http_proxy.as_deref().filter(|s| !s.is_empty())
                                {
                                    net_parts.push(format!("Proxy: {p}"));
                                }
                                if let Some(s) =
                                    cfg.tls_sni_override.as_deref().filter(|s| !s.is_empty())
                                {
                                    net_parts.push(format!("SNI: {s}"));
                                }
                                let net_summary =
                                    (!net_parts.is_empty()).then(|| net_parts.join(" · "));

                                settings_group_static(
                                    tr.group_server(),
                                    view()
                                        .gap_2()
                                        .child(
                                            text(if signed_in {
                                                tr.signed_in_as(&cfg.username, &cfg.server_host)
                                            } else {
                                                tr.not_signed_in().to_string()
                                            })
                                            .text_size(px(12.5))
                                            .text_color(pal.fg),
                                        )
                                        .children(net_summary.map(|summary| {
                                            text(summary)
                                                .text_size(px(11.5))
                                                .text_color(pal.muted)
                                        }))
                                        .child(
                                            view()
                                                .flex_row()
                                                .flex_wrap()
                                                .gap_2()
                                                .pt(px(2.0))
                                                .children(signed_in.then(|| {
                                                    action_btn(
                                                        tr.switch_server(),
                                                        pal.surface,
                                                        pal.fg,
                                                        Some(pal.border),
                                                        move || st_switch.open_relay_login(),
                                                    )
                                                }))
                                                .children(signed_in.then(|| {
                                                    action_btn(
                                                        tr.sign_out(),
                                                        pal.danger_bg,
                                                        pal.danger,
                                                        None,
                                                        move || {
                                                            st_signout.sign_out();
                                                            st_signout.close_settings();
                                                        },
                                                    )
                                                }))
                                                .children((!signed_in).then(|| {
                                                    action_btn(
                                                        tr.sign_in(),
                                                        pal.primary,
                                                        pal.primary_fg,
                                                        None,
                                                        move || st_signin.open_relay_login(),
                                                    )
                                                })),
                                        ),
                                    pal,
                                )
                            }))
                            // Section 3: Viewer Decode & Appearance (All platforms)
                            .child(dynamic(move || {
                                use relaydesk_core::codec::{
                                    CodecPreference, VideoCodecPreference, probe_local_capabilities,
                                };
                                use relaydesk_core::viewer::QualityPreset;
                                let pal = Palette::for_dark(st_video.dark_mode.get());
                                let tr = st_video.tr();
                                let cfg = st_video.get_config();
                                let cur_quality = cfg.quality_preset;
                                let cur_vcodec = cfg.viewer_video_codec;
                                let cur_dmode = cfg.viewer_decode_mode;
                                let decode_caps = probe_local_capabilities().decode;
                                let presets = [
                                    QualityPreset::AutoAbr,
                                    QualityPreset::Smooth,
                                    QualityPreset::Balanced,
                                    QualityPreset::High,
                                ];
                                let vcodec_opts = [
                                    VideoCodecPreference::Auto,
                                    VideoCodecPreference::H264Only,
                                ];
                                let dmode_opts = [
                                    CodecPreference::Auto,
                                    CodecPreference::HardwareOnly,
                                    CodecPreference::SoftwareOnly,
                                ];
                                let (decode_status_msg, decode_status_tone) =
                                    tr.viewer_decode_status(cur_vcodec, cur_dmode, &decode_caps);
                                let st_dark = st_video.clone();
                                let st_lang = st_video.clone();
                                let st_tray = st_video.clone();
                                settings_group_static(
                                    tr.group_video_system(),
                                    view()
                                        .gap_2()
                                        .child(
                                            view()
                                                .gap_2()
                                                .py(px(4.0))
                                                .child(
                                                    view()
                                                        .flex_row()
                                                        .flex_wrap()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap_2()
                                                        .child(
                                                            text(tr.quality_preset_label())
                                                                .text_size(px(13.0))
                                                                .text_color(pal.fg),
                                                        )
                                                        .child(
                                                            text(tr.quality_detail(cur_quality))
                                                                .text_size(px(11.5))
                                                                .text_color(pal.muted),
                                                        ),
                                                )
                                                .child(
                                                    view().flex_row().gap_1().children(
                                                        presets.into_iter().map(|p| {
                                                            let active = p == cur_quality;
                                                            let st_q = st_video.clone();
                                                            action_btn(
                                                                tr.quality_short(p),
                                                                if active {
                                                                    pal.primary
                                                                } else {
                                                                    pal.surface_alt
                                                                },
                                                                if active {
                                                                    pal.primary_fg
                                                                } else {
                                                                    pal.fg
                                                                },
                                                                (!active).then_some(pal.border),
                                                                move || st_q.set_quality_preset(p),
                                                            )
                                                            .flex_1()
                                                        }),
                                                    ),
                                                ),
                                        )
                                        .child(
                                            view()
                                                .gap_2()
                                                .py(px(4.0))
                                                .child(
                                                    view()
                                                        .flex_row()
                                                        .flex_wrap()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap_2()
                                                        .child(
                                                            text(tr.viewer_codec_label())
                                                                .text_size(px(13.0))
                                                                .text_color(pal.fg),
                                                        )
                                                        .child(
                                                            text(tr.viewer_codec_detail(
                                                                cur_vcodec,
                                                                cur_dmode,
                                                                &decode_caps,
                                                            ))
                                                            .text_size(px(11.5))
                                                            .text_color(pal.muted),
                                                        ),
                                                )
                                                .child(
                                                    view().flex_row().gap_1().children(
                                                        vcodec_opts.into_iter().map(|opt| {
                                                            let active = opt == cur_vcodec;
                                                            let h265_unavailable_sw = opt
                                                                == VideoCodecPreference::Auto
                                                                && cur_dmode
                                                                    == CodecPreference::SoftwareOnly
                                                                && decode_caps
                                                                    .sw_h265_backend
                                                                    .is_none();
                                                            let st_vc = st_video.clone();
                                                            action_btn(
                                                                tr.video_codec_short(opt),
                                                                if active {
                                                                    pal.primary
                                                                } else {
                                                                    pal.surface_alt
                                                                },
                                                                if active {
                                                                    pal.primary_fg
                                                                } else {
                                                                    pal.fg
                                                                },
                                                                (!active).then_some(pal.border),
                                                                move || {
                                                                    st_vc.set_viewer_video_codec(
                                                                        opt,
                                                                    )
                                                                },
                                                            )
                                                            .when(h265_unavailable_sw, |v| {
                                                                v.opacity(0.6)
                                                            })
                                                            .flex_1()
                                                        }),
                                                    ),
                                                ),
                                        )
                                        .child(
                                            view()
                                                .gap_2()
                                                .py(px(4.0))
                                                .child(
                                                    view()
                                                        .flex_row()
                                                        .flex_wrap()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap_2()
                                                        .child(
                                                            text(tr.viewer_decode_label())
                                                                .text_size(px(13.0))
                                                                .text_color(pal.fg),
                                                        )
                                                        .child(
                                                            text(tr.viewer_decode_detail(cur_dmode))
                                                                .text_size(px(11.5))
                                                                .text_color(pal.muted),
                                                        ),
                                                )
                                                .child(
                                                    view().flex_row().gap_1().children(
                                                        dmode_opts.into_iter().map(|opt| {
                                                            let active = opt == cur_dmode;
                                                            let st_dm = st_video.clone();
                                                            action_btn(
                                                                tr.viewer_decode_short(opt),
                                                                if active {
                                                                    pal.primary
                                                                } else {
                                                                    pal.surface_alt
                                                                },
                                                                if active {
                                                                    pal.primary_fg
                                                                } else {
                                                                    pal.fg
                                                                },
                                                                (!active).then_some(pal.border),
                                                                move || {
                                                                    st_dm.set_viewer_decode_mode(
                                                                        opt,
                                                                    )
                                                                },
                                                            )
                                                            .flex_1()
                                                        }),
                                                    ),
                                                )
                                                .child(capability_note(
                                                    decode_status_msg,
                                                    decode_status_tone,
                                                    pal,
                                                )),
                                        )
                                        .child(toggle_row(
                                            tr.appearance_dark(),
                                            None,
                                            st_video.dark_mode.get(),
                                            pal,
                                            move |_| st_dark.toggle_dark_mode(),
                                        ))
                                        .child(
                                            view()
                                                .flex_row()
                                                .items_center()
                                                .justify_between()
                                                .py(px(4.0))
                                                .child(
                                                    text(tr.language_label())
                                                        .text_size(px(13.0))
                                                        .text_color(pal.fg),
                                                )
                                                .child(action_btn(
                                                    if tr.is_zh() { "简体中文" } else { "English" },
                                                    pal.surface_alt,
                                                    pal.fg,
                                                    Some(pal.border),
                                                    move || st_lang.toggle_language(),
                                                )),
                                        )
                                        .children((!mobile).then(|| {
                                            use relaydesk_core::config::LogLevel;
                                            let cur_level = if cfg.log_level.trim().is_empty() {
                                                Some(LogLevel::Info)
                                            } else {
                                                LogLevel::parse(&cfg.log_level)
                                            };
                                            view()
                                                .gap_2()
                                                .py(px(4.0))
                                                .child(
                                                    view()
                                                        .flex_row()
                                                        .flex_wrap()
                                                        .items_center()
                                                        .justify_between()
                                                        .gap_2()
                                                        .child(
                                                            text(tr.log_level_label())
                                                                .text_size(px(13.0))
                                                                .text_color(pal.fg),
                                                        )
                                                        .child(
                                                            text(tr.log_level_detail(
                                                                &cfg.log_level,
                                                            ))
                                                            .text_size(px(11.5))
                                                            .text_color(pal.muted),
                                                        ),
                                                )
                                                .child(
                                                    view().flex_row().gap_1().children(
                                                        LogLevel::ALL.into_iter().map(|lvl| {
                                                            let active = cur_level == Some(lvl);
                                                            let st_lvl = st_video.clone();
                                                            action_btn(
                                                                tr.log_level_short(lvl),
                                                                if active {
                                                                    pal.primary
                                                                } else {
                                                                    pal.surface_alt
                                                                },
                                                                if active {
                                                                    pal.primary_fg
                                                                } else {
                                                                    pal.fg
                                                                },
                                                                (!active).then_some(pal.border),
                                                                move || st_lvl.set_log_level(lvl),
                                                            )
                                                            .flex_1()
                                                        }),
                                                    ),
                                                )
                                        }))
                                        .children(host_capable.then(|| {
                                            toggle_row(
                                                tr.close_to_tray(),
                                                None,
                                                cfg.minimize_to_tray,
                                                pal,
                                                move |next| {
                                                    st_tray
                                                        .update_config(|c| c.minimize_to_tray = next);
                                                    st_tray.save_config();
                                                },
                                            )
                                        })),
                                    pal,
                                )
                            }))
                            // Section 4: Windows Integration (Service & Virtual Display, Windows desktop only)
                            .children(
                                (st.bridge.supports_windows_service()
                                    || st.bridge.supports_windows_vdd())
                                .then(|| {
                                    let s = st_win.clone();
                                    dynamic(move || {
                                        let pal = Palette::for_dark(s.dark_mode.get());
                                        windows_integration_group(s.clone(), pal)
                                    })
                                }),
                            )
                            // Section 5: About (version, author, repository link, and config path)
                            .child(dynamic(move || {
                                let pal = Palette::for_dark(st_about.dark_mode.get());
                                let tr = st_about.tr();
                                let st_copy = st_about.clone();
                                let cfg_path = cfg_path_sig.get();
                                settings_group_static(
                                    tr.group_about(),
                                    view()
                                        .gap_2()
                                        .child(
                                            view()
                                                .flex_row()
                                                .flex_wrap()
                                                .items_center()
                                                .justify_between()
                                                .gap_2()
                                                .child(
                                                    view()
                                                        .flex_row()
                                                        .items_center()
                                                        .gap_2()
                                                        .child(
                                                            text("RelayDesk")
                                                                .text_size(px(13.0))
                                                                .font_weight(WEIGHT_HEADING)
                                                                .text_color(pal.fg),
                                                        )
                                                        .child(badge(
                                                            APP_VERSION,
                                                            pal.badge_bg,
                                                            pal.primary,
                                                        )),
                                                )
                                                .child(
                                                    text(format!(
                                                        "{} {APP_AUTHOR}",
                                                        tr.about_author_label()
                                                    ))
                                                    .text_size(px(12.0))
                                                    .text_color(pal.muted),
                                                ),
                                        )
                                        .child(
                                            view()
                                                .flex_row()
                                                .items_center()
                                                .justify_between()
                                                .gap_1()
                                                .child(
                                                    view()
                                                        .flex_1()
                                                        .cursor(Cursor::Pointer)
                                                        .hover(|s| s.opacity(0.8))
                                                        .active(|s| s.opacity(0.65))
                                                        .tooltip(tip(tr.open_repo_tip()))
                                                        .role(AccessibilityRole::Button)
                                                        .label(REPO_URL)
                                                        .on_press(move |_: &PressEvent| {
                                                            drop(open_url(REPO_URL));
                                                        })
                                                        .child(
                                                            text(REPO_URL)
                                                                .text_size(px(12.0))
                                                                .text_color(pal.primary),
                                                        ),
                                                )
                                                .child(icon_btn(
                                                    Icon::Copy,
                                                    13.5,
                                                    pal.muted,
                                                    pal.hover_surface,
                                                    Some(tr.copy()),
                                                    move || {
                                                        drop(set_clipboard_text(REPO_URL));
                                                        let copied = st_copy.tr().copied();
                                                        st_copy.show_toast(copied);
                                                    },
                                                )),
                                        )
                                        .child(view().h(px(1.0)).bg(pal.border))
                                        .child(
                                            text(format!("Config: {}", cfg_path.display()))
                                                .text_size(px(11.0))
                                                .text_color(pal.muted),
                                        ),
                                    pal,
                                )
                            })),
                    ),
                ),
        )
}

fn windows_integration_group(st: AppState, pal: Palette) -> impl IntoElement {
    let tr = st.tr();
    let has_svc = st.bridge.supports_windows_service();
    let has_vdd = st.bridge.supports_windows_vdd();
    let running = st.service_running.get();
    let installed = st.vdd_installed.get();

    let st_svc = st.clone();
    let st_vdd = st.clone();

    let integration_row =
        |title: &'static str,
         desc: &'static str,
         active: bool,
         status_label: &'static str,
         btn_label: &'static str,
         danger: bool,
         on_click: Box<dyn Fn()>| {
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    view()
                        .flex_1()
                        .gap_1()
                        .child(
                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(
                                    text(title)
                                        .text_size(px(13.0))
                                        .font_weight(WEIGHT_HEADING)
                                        .text_color(pal.fg),
                                )
                                .child(badge(
                                    status_label,
                                    if active {
                                        rgb(0x16a34a).opacity(0.16)
                                    } else {
                                        pal.badge_bg
                                    },
                                    if active { pal.success } else { pal.muted },
                                )),
                        )
                        .child(text(desc).text_size(px(12.0)).text_color(pal.muted)),
                )
                .child(action_btn(
                    btn_label,
                    if danger { pal.danger_bg } else { pal.primary },
                    if danger { pal.danger } else { pal.primary_fg },
                    None,
                    on_click,
                ))
        };

    settings_group_static(
        tr.group_windows_integration(),
        view()
            .gap_3()
            .child(
                text(tr.windows_integration_hint())
                    .text_size(px(11.5))
                    .text_color(pal.muted),
            )
            .children(has_svc.then(|| {
                let s = st_svc.clone();
                integration_row(
                    tr.windows_service_title(),
                    tr.windows_service_desc(),
                    running,
                    if running {
                        tr.pick("运行中", "Running")
                    } else {
                        tr.pick("未运行", "Stopped")
                    },
                    if running {
                        tr.uninstall_service()
                    } else {
                        tr.install_service()
                    },
                    running,
                    Box::new(move || {
                        let flag = if running {
                            "--uninstall-service"
                        } else {
                            "--install-service"
                        };
                        match s.bridge.launch_windows_service_uac(flag) {
                            Ok(()) => s.poll_windows_admin_status_after_uac(Some(!running), None),
                            Err(e) => s.show_toast(e.to_string()),
                        }
                    }),
                )
            }))
            .children((has_svc && has_vdd).then(|| view().h(px(1.0)).bg(pal.border)))
            .children(has_vdd.then(|| {
                let s = st_vdd.clone();
                integration_row(
                    tr.windows_vdd_title(),
                    tr.windows_vdd_desc(),
                    installed,
                    if installed {
                        tr.pick("已就绪", "Ready")
                    } else {
                        tr.pick("未安装", "Not Installed")
                    },
                    if installed {
                        tr.uninstall_vdd()
                    } else {
                        tr.install_vdd()
                    },
                    installed,
                    Box::new(move || {
                        let flag = if installed {
                            "--uninstall-vdd"
                        } else {
                            "--install-vdd"
                        };
                        match s.bridge.launch_windows_vdd_uac(flag) {
                            Ok(()) => s.poll_windows_admin_status_after_uac(None, Some(!installed)),
                            Err(e) => s.show_toast(e.to_string()),
                        }
                    }),
                )
            })),
        pal,
    )
}

fn capability_note(
    msg: String,
    tone: crate::i18n::StatusTone,
    pal: Palette,
) -> AnyElement {
    use crate::i18n::StatusTone;
    match tone {
        StatusTone::Danger => view()
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(8.0))
            .bg(pal.danger_bg)
            .border_1()
            .border_color(pal.danger)
            .child(text(msg).text_size(px(11.0)).text_color(pal.danger))
            .into_element(),
        StatusTone::Warn => view()
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(8.0))
            .bg(pal.surface_alt)
            .border_1()
            .border_color(pal.border)
            .child(text(msg).text_size(px(11.0)).text_color(pal.fg))
            .into_element(),
        StatusTone::Normal => text(msg)
            .text_size(px(11.0))
            .text_color(pal.muted)
            .into_element(),
    }
}

fn settings_group(
    title: impl IntoReactive<SharedString>,
    body: impl IntoElement,
    dark: Signal<bool>,
) -> impl IntoElement {
    view()
        .gap_2()
        .child(
            text(title)
                .text_size(px(12.5))
                .font_weight(WEIGHT_HEADING)
                .text_color(move || Palette::for_dark(dark.get()).muted),
        )
        .child(
            view()
                .p(px(12.0))
                .rounded(px(12.0))
                .bg(move || Palette::for_dark(dark.get()).surface_alt)
                .border_1()
                .border_color(move || Palette::for_dark(dark.get()).border)
                .child(body),
        )
}

fn settings_group_static(
    title: &'static str,
    body: impl IntoElement,
    pal: Palette,
) -> impl IntoElement {
    view()
        .gap_2()
        .child(
            text(title)
                .text_size(px(12.5))
                .font_weight(WEIGHT_HEADING)
                .text_color(pal.muted),
        )
        .child(
            view()
                .p(px(12.0))
                .rounded(px(12.0))
                .bg(pal.surface_alt)
                .border_1()
                .border_color(pal.border)
                .child(body),
        )
}
