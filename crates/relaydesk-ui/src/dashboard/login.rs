use super::*;

pub(super) fn login_card(st: AppState) -> impl IntoElement {
    let mobile = is_mobile();
    let dark = st.dark_mode;
    let lang = st.language;

    let st_submit = st.clone();
    let st_submit2 = st.clone();
    let st_proxy = st.clone();
    let st_skip = st.clone();
    let st_skip_lbl = st.clone();
    let st_err = st.clone();
    let st_proxy_in = st.clone();
    let signing_sig = st.signing_in;

    scroll()
        .flex_1()
        .bg(move || Palette::for_dark(dark.get()).bg)
        .child(
            view()
                .flex_1()
                .items_center()
                .justify_center()
                .p(px(if mobile { 16.0 } else { 32.0 }))
                .when(mobile, |v| v.pb_safe_area_plus(px(20.0)))
                .child(
                    view()
                        .w_full()
                        .max_w(px(420.0))
                        .p(px(if mobile { 20.0 } else { 28.0 }))
                        .gap_4()
                        .rounded(px(16.0))
                        .bg(move || Palette::for_dark(dark.get()).surface)
                        .border_1()
                        .border_color(move || Palette::for_dark(dark.get()).border)
                        .shadow_lg()
                        .child(
                            view()
                                .gap_1()
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .child(icon_view(
                                            Icon::Monitor,
                                            22.0,
                                            move || Palette::for_dark(dark.get()).primary,
                                        ))
                                        .child(
                                            text("RelayDesk")
                                                .text_size(px(22.0))
                                                .font_weight(WEIGHT_HEADING)
                                                .text_color(move || Palette::for_dark(dark.get()).fg),
                                        ),
                                )
                                .child(
                                    text(move || crate::i18n::Tr(lang.get()).welcome_subtitle())
                                        .text_size(px(13.0))
                                        .text_color(move || Palette::for_dark(dark.get()).muted),
                                ),
                        )
                        .child(
                            view()
                                .gap_3()
                                .child(labeled_field(
                                    move || crate::i18n::Tr(lang.get()).server_address(),
                                    styled_input(
                                        st.server_input,
                                        move || {
                                            crate::i18n::Tr(lang.get())
                                                .server_placeholder()
                                                .to_string()
                                        },
                                        false,
                                        dark,
                                    ),
                                    dark,
                                ))
                                .child(labeled_field(
                                    move || crate::i18n::Tr(lang.get()).username(),
                                    styled_input(
                                        st.username_input,
                                        move || crate::i18n::Tr(lang.get()).username().to_string(),
                                        false,
                                        dark,
                                    ),
                                    dark,
                                ))
                                .child(labeled_field(
                                    move || crate::i18n::Tr(lang.get()).password(),
                                    styled_input(
                                        st.password_input,
                                        move || crate::i18n::Tr(lang.get()).password().to_string(),
                                        true,
                                        dark,
                                    )
                                    .on_submit(move |_: &str| st_submit.sign_in()),
                                    dark,
                                ))
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .cursor(Cursor::Pointer)
                                        .hover(|s| s.opacity(0.8))
                                        .on_press(move |_: &PressEvent| {
                                            st_proxy.show_proxy.update(|v| *v = !*v);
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
                                    move || st_proxy_in.show_proxy.get(),
                                    move || {
                                        let st_adv = st.clone();
                                        view()
                                            .gap_3()
                                            .child(labeled_field(
                                                move || crate::i18n::Tr(lang.get()).http_proxy(),
                                                styled_input(
                                                    st_adv.proxy_input,
                                                    move || {
                                                        crate::i18n::Tr(lang.get())
                                                            .http_proxy_placeholder()
                                                            .to_string()
                                                    },
                                                    false,
                                                    dark,
                                                ),
                                                dark,
                                            ))
                                            .child(labeled_field(
                                                move || crate::i18n::Tr(lang.get()).tls_sni_label(),
                                                styled_input(
                                                    st_adv.tls_sni_input,
                                                    move || {
                                                        crate::i18n::Tr(lang.get())
                                                            .tls_sni_placeholder()
                                                            .to_string()
                                                    },
                                                    false,
                                                    dark,
                                                ),
                                                dark,
                                            ))
                                            .child(dynamic(move || {
                                                let has_sni =
                                                    !st_adv.tls_sni_input.get().trim().is_empty();
                                                let has_pin = st_adv
                                                    .get_config()
                                                    .tls_cert_sha256
                                                    .as_deref()
                                                    .is_some_and(|s| !s.trim().is_empty());
                                                (has_sni && !has_pin).then(|| {
                                                    let pal = Palette::for_dark(dark.get());
                                                    let tr = crate::i18n::Tr(lang.get());
                                                    text(tr.tls_sni_warn())
                                                        .text_size(px(11.5))
                                                        .text_color(pal.warning)
                                                })
                                            }))
                                    },
                                )),
                        )
                        .child(dynamic(move || {
                            let pal = Palette::for_dark(dark.get());
                            st_err.login_error.get().map(|err| {
                                view()
                                    .p(px(10.0))
                                    .rounded(px(8.0))
                                    .bg(pal.danger_bg)
                                    .child(
                                        text(err)
                                            .text_size(px(12.5))
                                            .text_color(pal.danger),
                                    )
                            })
                        }))
                        .child(
                            view()
                                .gap_2()
                                .child(
                                    view()
                                        .h(px(40.0))
                                        .rounded(px(10.0))
                                        .bg(move || Palette::for_dark(dark.get()).primary)
                                        .shadow_sm()
                                        .items_center()
                                        .justify_center()
                                        .disabled(move || signing_sig.get())
                                        .cursor(Cursor::Pointer)
                                        .hover(|s| s.opacity(0.9))
                                        .active(|s| s.opacity(0.78))
                                        .role(AccessibilityRole::Button)
                                        .on_press(move |_: &PressEvent| st_submit2.sign_in())
                                        .child(
                                            text(move || {
                                                let tr = crate::i18n::Tr(lang.get());
                                                if signing_sig.get() {
                                                    tr.signing_in()
                                                } else {
                                                    tr.sign_in_action()
                                                }
                                            })
                                            .text_size(px(14.0))
                                            .font_weight(WEIGHT_HEADING)
                                            .text_color(rgb(0xffffff)),
                                        ),
                                )
                                .child(
                                    view()
                                        .h(px(36.0))
                                        .rounded(px(10.0))
                                        .border_1()
                                        .border_color(move || Palette::for_dark(dark.get()).border)
                                        .items_center()
                                        .justify_center()
                                        .cursor(Cursor::Pointer)
                                        .hover(|s| s.bg(ADAPTIVE_HOVER_SURFACE))
                                        .active(|s| s.opacity(0.75))
                                        .role(AccessibilityRole::Button)
                                        .on_press(move |_: &PressEvent| {
                                            let was_signed_in = st_skip.is_signed_in();
                                            st_skip.dismiss_login();
                                            if !was_signed_in {
                                                st_skip.scan_lan();
                                            }
                                        })
                                        .child(
                                            text(move || {
                                                let tr = crate::i18n::Tr(lang.get());
                                                if st_skip_lbl.is_signed_in() {
                                                    tr.cancel()
                                                } else {
                                                    tr.use_lan_only()
                                                }
                                            })
                                            .text_size(px(13.0))
                                            .text_color(move || {
                                                Palette::for_dark(dark.get()).muted
                                            }),
                                        ),
                                ),
                        ),
                ),
        )
}
