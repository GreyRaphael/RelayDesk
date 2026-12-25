use crate::icons::{Icon, icon_view};
use crate::state::AppState;
use crate::theme::{Palette, action_btn, badge, is_mobile, styled_input, toggle_row};
use nsh_core::{geometry::Percentage, prelude::*};

/// Slide-over Settings drawer (responsive width on mobile; hides host/service/VDD sections on Android).
pub fn settings_drawer(st: AppState) -> impl IntoElement {
    let st_dyn = st.clone();
    dynamic(move || {
        if !st_dyn.settings_open.get() {
            return view().into_element();
        }
        let pal = Palette::for_dark(st_dyn.dark_mode.get());
        let tr = st_dyn.tr();
        let mobile = is_mobile();
        let cfg = st_dyn.get_config();
        let host_capable = st_dyn.is_host_capable();

        let st_close_bg = st_dyn.clone();
        let st_close_btn = st_dyn.clone();
        let st_save = st_dyn.clone();
        let st_signout = st_dyn.clone();
        let st_signin_open = st_dyn.clone();
        let st_codec = st_dyn.clone();
        let st_dark = st_dyn.clone();
        let st_lang = st_dyn.clone();
        let st_tray = st_dyn.clone();
        let st_privacy = st_dyn.clone();

        // Full-screen dimmed backdrop + right-aligned scrollable sheet
        view()
            .absolute()
            .inset_0()
            .flex_row()
            .justify_end()
            .bg(rgba(0x00000077))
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
                    .bg(pal.surface)
                    .border_l_1()
                    .border_color(pal.border)
                    // Drawer header
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px(px(16.0))
                            .py(px(14.0))
                            .border_b_1()
                            .border_color(pal.border)
                            .child(
                                text(tr.settings_title())
                                    .text_size(px(16.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(pal.fg),
                            )
                            .child(
                                view()
                                    .size(px(30.0))
                                    .rounded(px(8.0))
                                    .items_center()
                                    .justify_center()
                                    .active(|s| s.opacity(0.6))
                                    .role(AccessibilityRole::Button)
                                    .on_press(move |_: &PressEvent| {
                                        st_close_btn.settings_open.set(false);
                                    })
                                    .child(icon_view(Icon::Close, 16.0, pal.fg_hex)),
                            ),
                    )
                    // Scrollable settings body
                    .child(
                        scroll().flex_1().child(
                            view()
                                .p(px(16.0))
                                .gap_5()
                                // Section 1: Desktop-only Device & Access Security
                                .children(host_capable.then(|| {
                                    settings_group(
                                        tr.group_device(),
                                        view()
                                            .gap_3()
                                            .child(field_block(
                                                tr.device_name_label(),
                                                styled_input(
                                                    st_dyn.device_name_input,
                                                    tr.device_name_placeholder(),
                                                    false,
                                                    pal,
                                                ),
                                                pal,
                                            ))
                                            .child(field_block(
                                                tr.lan_pin_label(),
                                                styled_input(
                                                    st_dyn.lan_pin_input,
                                                    tr.lan_pin_placeholder(),
                                                    true,
                                                    pal,
                                                ),
                                                pal,
                                            ))
                                            .child(toggle_row(
                                                tr.privacy_blackout_label(),
                                                Some(tr.privacy_blackout_desc().into()),
                                                cfg.privacy_blackout,
                                                pal,
                                                move |next| {
                                                    st_privacy
                                                        .update_config(|c| c.privacy_blackout = next);
                                                    st_privacy.save_config();
                                                    if st_privacy.host_running.get_untracked() {
                                                        let c = st_privacy.get_config_untracked();
                                                        let _ = st_privacy.bridge.start_host(&c);
                                                    }
                                                },
                                            )),
                                        pal,
                                    )
                                }))
                                // Section 2: Relay Server & Account (All platforms)
                                .child(settings_group(
                                    tr.group_server(),
                                    view()
                                        .gap_3()
                                        .child(
                                            text(if cfg.auth_token.is_some() {
                                                tr.signed_in_as(&cfg.username, &cfg.server_host)
                                            } else {
                                                tr.not_signed_in().to_string()
                                            })
                                            .text_size(px(12.5))
                                            .text_color(pal.muted),
                                        )
                                        .child(field_block(
                                            tr.server_address(),
                                            styled_input(
                                                st_dyn.server_input,
                                                tr.server_placeholder(),
                                                false,
                                                pal,
                                            ),
                                            pal,
                                        ))
                                        .child(field_block(
                                            tr.http_proxy(),
                                            styled_input(
                                                st_dyn.proxy_input,
                                                tr.http_proxy_placeholder(),
                                                false,
                                                pal,
                                            ),
                                            pal,
                                        ))
                                        .child(
                                            view()
                                                .flex_row()
                                                .gap_2()
                                                .child(action_btn(
                                                    tr.save_settings(),
                                                    pal.primary,
                                                    pal.primary_fg,
                                                    None,
                                                    move || st_save.save_settings_inputs(),
                                                ))
                                                .children(cfg.auth_token.is_some().then(|| {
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
                                                .children(cfg.auth_token.is_none().then(|| {
                                                    action_btn(
                                                        tr.sign_in(),
                                                        pal.surface_alt,
                                                        pal.primary,
                                                        Some(pal.border),
                                                        move || {
                                                            st_signin_open.lan_only_mode.set(false);
                                                            st_signin_open.settings_open.set(false);
                                                        },
                                                    )
                                                })),
                                        ),
                                    pal,
                                ))
                                // Section 3: Video & Appearance (All platforms)
                                .child(settings_group(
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
                                            st_dyn.dark_mode.get(),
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
                                ))
                                // Section 4: Windows Background Service (Windows desktop only)
                                .children(
                                    st_dyn
                                        .bridge
                                        .supports_windows_service()
                                        .then(|| windows_service_group(st_dyn.clone(), pal)),
                                )
                                // Section 5: Windows Virtual Display (Windows desktop only)
                                .children(
                                    st_dyn
                                        .bridge
                                        .supports_windows_vdd()
                                        .then(|| windows_vdd_group(st_dyn.clone(), pal)),
                                )
                                // Config path footnote
                                .child(
                                    text(format!(
                                        "Config: {}",
                                        st_dyn.config_path.get().display()
                                    ))
                                    .text_size(px(11.0))
                                    .text_color(pal.muted),
                                ),
                        ),
                    ),
            )
            .into_element()
    })
}

fn windows_service_group(st: AppState, pal: Palette) -> impl IntoElement {
    let tr = st.tr();
    let running = st.service_running.get();
    let st_ins = st.clone();
    let st_un = st.clone();
    let st_chk = st.clone();
    settings_group(
        tr.group_windows_service(),
        view()
            .gap_2()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(badge(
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
                            if let Err(e) = st_ins.bridge.launch_windows_service_uac("--install-service") {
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
                            if let Err(e) = st_un.bridge.launch_windows_service_uac("--uninstall-service") {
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

    settings_group(
        tr.group_windows_vdd(),
        view()
            .gap_2()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(badge(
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
                    if st_auto.host_running.get_untracked() {
                        let c = st_auto.get_config_untracked();
                        let _ = st_auto.bridge.start_host(&c);
                    }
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
                                if let Err(e) = st_ins.bridge.launch_windows_vdd_uac("--install-vdd") {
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
                                    if let Err(e) = st_un.bridge.launch_windows_vdd_uac("--uninstall-vdd") {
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
    title: &'static str,
    body: impl IntoElement,
    pal: Palette,
) -> impl IntoElement {
    view()
        .gap_2()
        .child(
            text(title)
                .text_size(px(12.5))
                .font_weight(FontWeight::SEMIBOLD)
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

fn field_block(label: &'static str, field: Input, pal: Palette) -> impl IntoElement {
    view()
        .gap_1()
        .child(
            text(label)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(pal.muted),
        )
        .child(field)
}
