use super::*;

pub(crate) fn pin_prompt_modal(st: AppState) -> impl IntoElement {
    let mobile = is_mobile();
    let dark = st.dark_mode;
    let lang = st.language;
    let state = st.pin_prompt.clone();
    let ps_clear = state.clone();
    effect(move || {
        if !ps_clear.input.get().trim().is_empty() && ps_clear.error.get_untracked().is_some() {
            ps_clear.error.set(None);
        }
    });
    let ps_cond = state.clone();
    let ps_body = state.clone();

    when(
        move || ps_cond.prompt.get().is_some(),
        move || {
            let is_connect = matches!(
                ps_body.prompt.get_untracked(),
                Some(PinPrompt::ConnectLan { .. })
            );
            let ps_backdrop = ps_body.clone();
            let ps_esc = ps_body.clone();
            let ps_inp_esc = ps_body.clone();
            let ps_title = ps_body.clone();
            let ps_desc = ps_body.clone();
            let ps_submit = ps_body.clone();
            let st_submit = st.clone();
            let ps_err = ps_body.clone();
            let ps_btns = ps_body.clone();
            let st_btns = st.clone();

            if !mobile {
                let ps_key_esc = ps_body.clone();
                nsh_core::element::on_key("escape", move |_| {
                    ps_key_esc.close();
                });
            }

            view()
                .absolute()
                .inset_0()
                .items_center()
                .justify_center()
                .p(px(16.0))
                .pb(move || {
                    if mobile {
                        keyboard_height()
                    } else {
                        px(0.0)
                    }
                })
                // Dimmed backdrop is a sibling behind the card so clicks inside the card never dismiss it.
                .child(
                    view()
                        .test_id("pin-modal-backdrop")
                        .absolute()
                        .inset_0()
                        .bg(rgba(0x00000077))
                        .on_press(move |_: &PressEvent| ps_backdrop.close()),
                )
                .child(
                    view()
                        .relative()
                        .w_full()
                        .max_w(px(380.0))
                        .max_h_full()
                        .rounded(px(14.0))
                        .bg(move || Palette::for_dark(dark.get()).surface)
                        .border_1()
                        .border_color(move || Palette::for_dark(dark.get()).border)
                        .shadow_2xl()
                        .overflow_hidden()
                        .on_key_down(move |ev: &KeyEvent| {
                            if ev.key.as_ref() == "Escape" && !ev.is_composing {
                                ps_esc.close();
                            }
                        })
                        .child(
                            scroll().max_h_full().child(
                                view().p(px(20.0)).gap_3()
                        .child(
                            view()
                                .gap_1()
                                .child(
                                    text(move || {
                                        let tr = crate::i18n::Tr(lang.get());
                                        match ps_title.prompt.get() {
                                            Some(PinPrompt::ConnectLan { name, .. }) => {
                                                tr.enter_pin_title(&name)
                                            }
                                            Some(PinPrompt::EditLocal) => {
                                                tr.edit_pin_title().to_string()
                                            }
                                            None => String::new(),
                                        }
                                    })
                                    .text_size(px(15.5))
                                    .font_weight(WEIGHT_HEADING)
                                    .text_color(move || Palette::for_dark(dark.get()).fg),
                                )
                                .child(
                                    text(move || {
                                        let tr = crate::i18n::Tr(lang.get());
                                        match ps_desc.prompt.get() {
                                            Some(PinPrompt::ConnectLan { ip, port, .. }) => {
                                                format!("{ip}:{port}")
                                            }
                                            Some(PinPrompt::EditLocal) => {
                                                tr.edit_pin_desc().to_string()
                                            }
                                            None => String::new(),
                                        }
                                    })
                                    .text_size(px(12.5))
                                    .text_color(move || Palette::for_dark(dark.get()).muted),
                                ),
                        )
                        // Input stays statically mounted while open so theme/language/error changes never drop focus.
                        .child(
                            styled_input(
                                ps_body.input,
                                move || {
                                    let tr = crate::i18n::Tr(lang.get());
                                    if is_connect {
                                        tr.direct_pin_placeholder().to_string()
                                    } else {
                                        tr.lan_pin_placeholder().to_string()
                                    }
                                },
                                is_connect,
                                dark,
                            )
                            .auto_focus(true)
                            .select_text_on_focus(!is_connect)
                            .label(move || {
                                let tr = crate::i18n::Tr(lang.get());
                                if is_connect {
                                    tr.direct_pin_placeholder().to_string()
                                } else {
                                    tr.lan_pin_placeholder().to_string()
                                }
                            })
                            .on_key_press(move |k: &str| {
                                if k == "Escape" {
                                    ps_inp_esc.close();
                                }
                            })
                            .on_submit(move |_: &str| ps_submit.submit(&st_submit)),
                        )
                        .child(dynamic(move || {
                            let pal = Palette::for_dark(dark.get());
                            ps_err.error.get().map(|err| {
                                view()
                                    .px(px(10.0))
                                    .py(px(7.0))
                                    .rounded(px(8.0))
                                    .bg(pal.danger_bg)
                                    .child(text(err).text_size(px(12.0)).text_color(pal.danger))
                            })
                        }))
                        .child(dynamic(move || {
                            let pal = Palette::for_dark(dark.get());
                            let tr = crate::i18n::Tr(lang.get());
                            let ps_cancel = ps_btns.clone();
                            let ps_ok = ps_btns.clone();
                            let st_ok = st_btns.clone();
                            view()
                                .flex_row()
                                .justify_end()
                                .gap_2()
                                .child(action_btn(
                                    tr.cancel(),
                                    pal.surface_alt,
                                    pal.fg,
                                    Some(pal.border),
                                    move || ps_cancel.close(),
                                ))
                                .child(action_btn(
                                    if is_connect {
                                        tr.connect_now()
                                    } else {
                                        tr.save_settings()
                                    },
                                    pal.primary,
                                    pal.primary_fg,
                                    None,
                                    move || ps_ok.submit(&st_ok),
                                ))
                        })),
                            ),
                        ),
                )
        },
    )
}
