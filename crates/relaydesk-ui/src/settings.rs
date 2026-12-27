use crate::icons::{Icon, icon_view};
use crate::state::AppState;
use crate::theme::{
    ADAPTIVE_HOVER_SURFACE, Palette, WEIGHT_HEADING, action_btn, badge, is_mobile, labeled_field,
    styled_input, tip, toggle_row,
};
use nsh_core::{geometry::Percentage, prelude::*};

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
    let st_privacy = st.clone();
    let st_server_meta = st.clone();
    let st_server_adv = st.clone();
    let st_server_adv_toggle = st.clone();
    let st_server_insec = st.clone();
    let st_server_btns = st.clone();
    let st_video = st.clone();
    let st_win_svc = st.clone();
    let st_win_vdd = st.clone();
    let st_footer = st.clone();
    let cfg_path_sig = st.config_path;
    let close_ref = element_ref();

    // On desktop, bind Escape globally while the sheet is mounted, handle Escape from inputs
    // (after IME cancellation), and focus the Close button on open so keyboard focus leaves any
    // underlying canvas immediately (even on Linux GTK where clicking buttons skips canvas blur).
    if !mobile {
        let st_esc_key = st.clone();
        nsh_core::element::on_key("escape", move |_| {
            st_esc_key.settings_open.set(false);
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
                s.settings_open.set(false);
            }
        })
    };

    // Full-screen dimmed backdrop + right-aligned scrollable sheet
    view()
        .absolute()
        .inset_0()
        .flex_row()
        .justify_end()
        .bg(rgba(0x00000077))
        .on_key_down(move |ev: &KeyEvent| {
            if ev.key.as_ref() == "Escape" && !ev.is_composing {
                st_esc_down.settings_open.set(false);
            }
        })
        .child(
            view()
                .flex_1()
                .on_press(move |_: &PressEvent| st_close_bg.settings_open.set(false)),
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
                                    st_close_btn.settings_open.set(false);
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
                                        .child(labeled_field(
                                            move || crate::i18n::Tr(lang.get()).device_name_label(),
                                            esc_input(styled_input(
                                                st.device_name_input,
                                                move || {
                                                    crate::i18n::Tr(lang.get())
                                                        .device_name_placeholder()
                                                        .to_string()
                                                },
                                                false,
                                                dark,
                                            )),
                                            dark,
                                        ))
                                        .child(labeled_field(
                                            move || crate::i18n::Tr(lang.get()).lan_pin_label(),
                                            esc_input(styled_input(
                                                st.lan_pin_input,
                                                move || {
                                                    crate::i18n::Tr(lang.get())
                                                        .lan_pin_placeholder()
                                                        .to_string()
                                                },
                                                true,
                                                dark,
                                            )),
                                            dark,
                                        ))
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
                                        })),
                                    dark,
                                )
                            }))
                            // Section 2: Relay Server & Account (All platforms)
                            .child(settings_group(
                                move || crate::i18n::Tr(lang.get()).group_server(),
                                view()
                                    .gap_3()
                                    .child(
                                        text(move || {
                                            let tr = st_server_meta.tr();
                                            let cfg = st_server_meta.get_config();
                                            if cfg.auth_token.is_some() {
                                                tr.signed_in_as(&cfg.username, &cfg.server_host)
                                            } else {
                                                tr.not_signed_in().to_string()
                                            }
                                        })
                                        .text_size(px(12.5))
                                        .text_color(move || Palette::for_dark(dark.get()).muted),
                                    )
                                    .child(labeled_field(
                                        move || crate::i18n::Tr(lang.get()).server_address(),
                                        esc_input(styled_input(
                                            st.server_input,
                                            move || {
                                                crate::i18n::Tr(lang.get())
                                                    .server_placeholder()
                                                    .to_string()
                                            },
                                            false,
                                            dark,
                                        )),
                                        dark,
                                    ))
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .cursor(Cursor::Pointer)
                                            .hover(|s| s.opacity(0.8))
                                            .on_press(move |_: &PressEvent| {
                                                st_server_adv_toggle.show_proxy.update(|v| *v = !*v);
                                            })
                                            .child(
                                                text(move || {
                                                    crate::i18n::Tr(lang.get()).advanced_network()
                                                })
                                                .text_size(px(12.0))
                                                .text_color(move || {
                                                    Palette::for_dark(dark.get()).primary
                                                }),
                                            ),
                                    )
                                    .child(when(
                                        move || st_server_adv.show_proxy.get(),
                                        move || {
                                            let st_insec = st_server_insec.clone();
                                            view()
                                                .gap_3()
                                                .child(labeled_field(
                                                    move || crate::i18n::Tr(lang.get()).http_proxy(),
                                                    esc_input(styled_input(
                                                        st.proxy_input,
                                                        move || {
                                                            crate::i18n::Tr(lang.get())
                                                                .http_proxy_placeholder()
                                                                .to_string()
                                                        },
                                                        false,
                                                        dark,
                                                    )),
                                                    dark,
                                                ))
                                                .child(labeled_field(
                                                    move || {
                                                        crate::i18n::Tr(lang.get()).tls_sni_label()
                                                    },
                                                    esc_input(styled_input(
                                                        st.tls_sni_input,
                                                        move || {
                                                            crate::i18n::Tr(lang.get())
                                                                .tls_sni_placeholder()
                                                                .to_string()
                                                        },
                                                        false,
                                                        dark,
                                                    )),
                                                    dark,
                                                ))
                                                .child(labeled_field(
                                                    move || {
                                                        crate::i18n::Tr(lang.get()).tls_pin_label()
                                                    },
                                                    esc_input(styled_input(
                                                        st.tls_pin_input,
                                                        move || {
                                                            crate::i18n::Tr(lang.get())
                                                                .tls_pin_placeholder()
                                                                .to_string()
                                                        },
                                                        false,
                                                        dark,
                                                    )),
                                                    dark,
                                                ))
                                                .child(dynamic(move || {
                                                    let pal = Palette::for_dark(dark.get());
                                                    let tr = crate::i18n::Tr(lang.get());
                                                    let checked =
                                                        st_insec.tls_insecure_input.get();
                                                    let sig = st_insec.tls_insecure_input;
                                                    toggle_row(
                                                        tr.tls_insecure_label(),
                                                        Some(tr.tls_insecure_desc().into()),
                                                        checked,
                                                        pal,
                                                        move |next| sig.set(next),
                                                    )
                                                }))
                                        },
                                    ))
                                    .child(dynamic(move || {
                                        let pal = Palette::for_dark(st_server_btns.dark_mode.get());
                                        let tr = st_server_btns.tr();
                                        let signed_in = st_server_btns.is_signed_in();
                                        let st_signout = st_server_btns.clone();
                                        let st_signin = st_server_btns.clone();
                                        view()
                                            .flex_row()
                                            .gap_2()
                                            .children(signed_in.then(|| {
                                                action_btn(
                                                    tr.sign_out(),
                                                    pal.danger_bg,
                                                    pal.danger,
                                                    None,
                                                    move || {
                                                        st_signout.sign_out();
                                                        st_signout.settings_open.set(false);
                                                    },
                                                )
                                            }))
                                            .children((!signed_in).then(|| {
                                                action_btn(
                                                    tr.sign_in(),
                                                    pal.surface_alt,
                                                    pal.primary,
                                                    Some(pal.border),
                                                    move || {
                                                        st_signin.active_tab.set(None);
                                                        st_signin.show_login.set(true);
                                                        st_signin.settings_open.set(false);
                                                    },
                                                )
                                            }))
                                    })),
                                dark,
                            ))
                            // Section 3: Video & Appearance (All platforms)
                            .child(dynamic(move || {
                                let pal = Palette::for_dark(st_video.dark_mode.get());
                                let tr = st_video.tr();
                                let cfg = st_video.get_config();
                                let st_codec = st_video.clone();
                                let st_dark = st_video.clone();
                                let st_lang = st_video.clone();
                                let st_tray = st_video.clone();
                                settings_group_static(
                                    tr.group_video_system(),
                                    view()
                                        .gap_2()
                                        .child(
                                            view()
                                                .flex_row()
                                                .items_center()
                                                .justify_between()
                                                .py(px(4.0))
                                                .child(
                                                    text(tr.codec_label())
                                                        .text_size(px(13.0))
                                                        .text_color(pal.fg),
                                                )
                                                .child(action_btn(
                                                    tr.codec_label_value(cfg.codec_preference),
                                                    pal.surface_alt,
                                                    pal.fg,
                                                    Some(pal.border),
                                                    move || st_codec.cycle_codec_preference(),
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
                            // Section 4: Windows Background Service (Windows desktop only)
                            .children(st.bridge.supports_windows_service().then(|| {
                                let s = st_win_svc.clone();
                                dynamic(move || {
                                    let pal = Palette::for_dark(s.dark_mode.get());
                                    windows_service_group(s.clone(), pal)
                                })
                            }))
                            // Section 5: Windows Virtual Display (Windows desktop only)
                            .children(st.bridge.supports_windows_vdd().then(|| {
                                let s = st_win_vdd.clone();
                                dynamic(move || {
                                    let pal = Palette::for_dark(s.dark_mode.get());
                                    windows_vdd_group(s.clone(), pal)
                                })
                            }))
                            // Config path footnote
                            .child(
                                text(move || format!("Config: {}", cfg_path_sig.get().display()))
                                    .text_size(px(11.0))
                                    .text_color(move || Palette::for_dark(dark.get()).muted),
                            ),
                    ),
                )
                // Sticky bottom save footer: memoize `has_unsaved_settings()` so typing in fields
                // only rebuilds the footer when dirty state flips between clean and unsaved.
                .child({
                    let st_dirty = st_footer.clone();
                    let is_dirty = nsh_core::element::reactive::computed(move || {
                        st_dirty.has_unsaved_settings()
                    });
                    dynamic(move || {
                        let pal = Palette::for_dark(st_footer.dark_mode.get());
                        let tr = st_footer.tr();
                        let dirty = is_dirty.get();
                        let st_save = st_footer.clone();
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .px(px(16.0))
                            .pt(px(12.0))
                            .when(mobile, |v| v.pb_safe_area_plus(px(12.0)))
                            .when(!mobile, |v| v.pb(px(12.0)))
                            .bg(pal.surface)
                            .border_t_1()
                            .border_color(pal.border)
                            .child(
                                text(if dirty {
                                    tr.settings_unsaved_hint()
                                } else {
                                    tr.settings_autosave_hint()
                                })
                                .flex_1()
                                .text_size(px(12.0))
                                .text_color(if dirty { pal.warning } else { pal.muted }),
                            )
                            .child(action_btn(
                                tr.save_apply(),
                                if dirty { pal.primary } else { pal.surface_alt },
                                if dirty { pal.primary_fg } else { pal.fg },
                                if dirty { None } else { Some(pal.border) },
                                move || st_save.save_settings_inputs(),
                            ))
                    })
                }),
        )
}

fn windows_service_group(st: AppState, pal: Palette) -> impl IntoElement {
    let tr = st.tr();
    let running = st.service_running.get();
    let st_ins = st.clone();
    let st_un = st.clone();
    let st_chk = st.clone();
    settings_group_static(
        tr.group_windows_service(),
        view()
            .gap_2()
            .child(
                view().flex_row().items_center().gap_2().child(badge(
                    if running {
                        tr.pick("运行中", "Running")
                    } else {
                        tr.pick("未安装 / 已停止", "Stopped")
                    },
                    if running {
                        rgb(0x16a34a).opacity(0.16)
                    } else {
                        pal.badge_bg
                    },
                    if running { pal.success } else { pal.muted },
                )),
            )
            .child(
                text(tr.windows_service_desc())
                    .text_size(px(12.0))
                    .text_color(pal.muted),
            )
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap_2()
                    .child(action_btn(
                        tr.install_service(),
                        pal.primary,
                        pal.primary_fg,
                        None,
                        move || {
                            if let Err(e) =
                                st_ins.bridge.launch_windows_service_uac("--install-service")
                            {
                                st_ins.show_toast(e.to_string());
                            }
                        },
                    ))
                    .child(action_btn(
                        tr.uninstall_service(),
                        pal.danger_bg,
                        pal.danger,
                        None,
                        move || {
                            if let Err(e) =
                                st_un.bridge.launch_windows_service_uac("--uninstall-service")
                            {
                                st_un.show_toast(e.to_string());
                            }
                        },
                    ))
                    .child(action_btn(
                        tr.check_status(),
                        pal.surface_alt,
                        pal.fg,
                        Some(pal.border),
                        move || st_chk.refresh_windows_admin_status(),
                    )),
            ),
        pal,
    )
}

fn windows_vdd_group(st: AppState, pal: Palette) -> impl IntoElement {
    let tr = st.tr();
    let installed = st.vdd_installed.get();
    let count = st.vdd_count.get();
    let cfg = st.get_config();

    let st_auto = st.clone();
    let st_ins = st.clone();
    let st_un = st.clone();
    let st_add = st.clone();
    let st_rem = st.clone();
    let st_chk = st.clone();

    settings_group_static(
        tr.group_windows_vdd(),
        view()
            .gap_2()
            .child(
                view().flex_row().items_center().gap_2().child(badge(
                    if installed {
                        if tr.is_zh() {
                            format!("已安装 · {count} 屏")
                        } else {
                            format!("Installed · {count}")
                        }
                    } else {
                        tr.pick("未安装驱动", "Not Installed").to_string()
                    },
                    if installed {
                        rgb(0x16a34a).opacity(0.16)
                    } else {
                        pal.badge_bg
                    },
                    if installed { pal.success } else { pal.muted },
                )),
            )
            .child(
                text(tr.windows_vdd_desc())
                    .text_size(px(12.0))
                    .text_color(pal.muted),
            )
            .child(toggle_row(
                tr.auto_vdd_label(),
                None,
                cfg.virtual_display,
                pal,
                move |next| {
                    st_auto.update_config(|c| c.virtual_display = next);
                    st_auto.save_config();
                    st_auto.reload_running_host();
                },
            ))
            .child(
                view()
                    .flex_row()
                    .flex_wrap()
                    .gap_2()
                    .children((!installed).then(|| {
                        action_btn(
                            tr.install_vdd(),
                            pal.primary,
                            pal.primary_fg,
                            None,
                            move || {
                                if let Err(e) =
                                    st_ins.bridge.launch_windows_vdd_uac("--install-vdd")
                                {
                                    st_ins.show_toast(e.to_string());
                                }
                            },
                        )
                    }))
                    .children(installed.then(|| {
                        view()
                            .flex_row()
                            .flex_wrap()
                            .gap_2()
                            .child(action_btn(
                                tr.add_vdd(),
                                pal.primary,
                                pal.primary_fg,
                                None,
                                move || match st_add.bridge.plug_windows_vdd(true) {
                                    Ok(()) => st_add.refresh_windows_admin_status(),
                                    Err(e) => st_add.show_toast(e.to_string()),
                                },
                            ))
                            .child(action_btn(
                                tr.remove_vdd(),
                                pal.surface_alt,
                                pal.fg,
                                Some(pal.border),
                                move || match st_rem.bridge.plug_windows_vdd(false) {
                                    Ok(()) => st_rem.refresh_windows_admin_status(),
                                    Err(e) => st_rem.show_toast(e.to_string()),
                                },
                            ))
                            .child(action_btn(
                                tr.uninstall_vdd(),
                                pal.danger_bg,
                                pal.danger,
                                None,
                                move || {
                                    if let Err(e) =
                                        st_un.bridge.launch_windows_vdd_uac("--uninstall-vdd")
                                    {
                                        st_un.show_toast(e.to_string());
                                    }
                                },
                            ))
                    }))
                    .child(action_btn(
                        tr.check_status(),
                        pal.surface_alt,
                        pal.fg,
                        Some(pal.border),
                        move || st_chk.refresh_windows_admin_status(),
                    )),
            ),
        pal,
    )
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
