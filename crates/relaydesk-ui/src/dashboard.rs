use crate::icons::{Icon, icon_view};
use crate::state::AppState;
use crate::theme::{
    ADAPTIVE_HOVER_SURFACE, Palette, WEIGHT_HEADING, action_btn, badge, icon_btn, is_mobile,
    labeled_field, styled_input, toggle_row,
};
use nsh_core::prelude::*;
use relaydesk_core::{HostStatus, config::SavedDeviceKind};

/// Main Devices Dashboard or Login Onboarding Card (fine-grained: inputs never lose focus).
pub fn dashboard_view(st: AppState) -> impl IntoElement {
    let st_cond = st.clone();
    let st_login = st.clone();
    let st_dash = st.clone();
    when(
        move || !st_cond.is_signed_in() && !st_cond.lan_only_mode.get(),
        move || login_card(st_login.clone()),
    )
    .otherwise(move || devices_dashboard(st_dash.clone()))
}

fn login_card(st: AppState) -> impl IntoElement {
    let mobile = is_mobile();
    let dark = st.dark_mode;
    let lang = st.language;

    let st_submit = st.clone();
    let st_submit2 = st.clone();
    let st_proxy = st.clone();
    let st_skip = st.clone();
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
                                        .child(icon_view(Icon::Monitor, 22.0, "#2563eb"))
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
                                        labeled_field(
                                            move || crate::i18n::Tr(lang.get()).http_proxy(),
                                            styled_input(
                                                st.proxy_input,
                                                move || {
                                                    crate::i18n::Tr(lang.get())
                                                        .http_proxy_placeholder()
                                                        .to_string()
                                                },
                                                false,
                                                dark,
                                            ),
                                            dark,
                                        )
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
                                            st_skip.lan_only_mode.set(true);
                                            st_skip.scan_lan();
                                        })
                                        .child(
                                            text(move || {
                                                crate::i18n::Tr(lang.get()).use_lan_only()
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

fn devices_dashboard(st: AppState) -> impl IntoElement {
    let mobile = is_mobile();
    let dark = st.dark_mode;
    let lang = st.language;

    let st_host = st.clone();
    let st_actions = st.clone();
    let st_dir_cond = st.clone();
    let st_dir_bar = st.clone();
    let st_lists = st.clone();

    scroll()
        .flex_1()
        .bg(move || Palette::for_dark(dark.get()).bg)
        .child(
            view()
                .w_full()
                .max_w(px(980.0))
                .self_center()
                .p(px(if mobile { 12.0 } else { 20.0 }))
                .when(mobile, |v| v.pb_safe_area_plus(px(20.0)))
                .gap_4()
                // Desktop-only Host Hero Card (never rendered on Android!)
                .children(st.is_host_capable().then(|| {
                    let s = st_host.clone();
                    dynamic(move || {
                        let pal = Palette::for_dark(s.dark_mode.get());
                        host_hero_card(s.clone(), pal)
                    })
                }))
                // Search + Action Bar (statically mounted so search Input NEVER loses focus!)
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            styled_input(
                                st.search_query,
                                move || {
                                    crate::i18n::Tr(lang.get())
                                        .search_placeholder()
                                        .to_string()
                                },
                                false,
                                dark,
                            )
                            .flex_1()
                            .min_w(px(180.0)),
                        )
                        .child(dynamic(move || {
                            let pal = Palette::for_dark(st_actions.dark_mode.get());
                            let tr = st_actions.tr();
                            let signed_in = st_actions.is_signed_in();
                            let direct_open = st_actions.direct_open.get();
                            let st_ref = st_actions.clone();
                            let st_sign_in_back = st_actions.clone();
                            let st_scan = st_actions.clone();
                            let st_dir_toggle = st_actions.clone();

                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .children(signed_in.then(|| {
                                    let loading = st_actions.devices_loading.get();
                                    action_btn(
                                        if loading { "..." } else { tr.refresh() },
                                        pal.surface,
                                        pal.fg,
                                        Some(pal.border),
                                        move || st_ref.refresh_devices(),
                                    )
                                }))
                                .children((!signed_in).then(|| {
                                    action_btn(
                                        tr.back_to_sign_in(),
                                        pal.surface,
                                        pal.primary,
                                        Some(pal.border),
                                        move || st_sign_in_back.lan_only_mode.set(false),
                                    )
                                }))
                                .child(action_btn(
                                    if st_actions.lan_scanning.get() {
                                        "..."
                                    } else {
                                        tr.scan_lan()
                                    },
                                    pal.surface,
                                    pal.fg,
                                    Some(pal.border),
                                    move || st_scan.scan_lan(),
                                ))
                                .child(action_btn(
                                    tr.direct_connect_btn(),
                                    if direct_open { pal.primary } else { pal.surface },
                                    if direct_open { pal.primary_fg } else { pal.fg },
                                    Some(pal.border),
                                    move || st_dir_toggle.direct_open.update(|v| *v = !*v),
                                ))
                        })),
                )
                // Collapsible LAN Direct IP:Port + PIN Bar (statically mounted while open)
                .child(when(
                    move || st_dir_cond.direct_open.get(),
                    move || {
                        let st_go1 = st_dir_bar.clone();
                        let st_go2 = st_dir_bar.clone();
                        view()
                            .p(px(12.0))
                            .rounded(px(12.0))
                            .bg(move || Palette::for_dark(dark.get()).surface)
                            .border_1()
                            .border_color(move || Palette::for_dark(dark.get()).primary)
                            .shadow_sm()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                styled_input(
                                    st_dir_bar.direct_ip,
                                    move || {
                                        crate::i18n::Tr(lang.get())
                                            .direct_ip_placeholder()
                                            .to_string()
                                    },
                                    false,
                                    dark,
                                )
                                .flex_1()
                                .min_w(px(190.0)),
                            )
                            .child(
                                styled_input(
                                    st_dir_bar.direct_pin,
                                    move || {
                                        crate::i18n::Tr(lang.get())
                                            .direct_pin_placeholder()
                                            .to_string()
                                    },
                                    true,
                                    dark,
                                )
                                .w(px(160.0))
                                .on_submit(move |_: &str| st_go1.connect_direct_form()),
                            )
                            .child(action_btn(
                                move || crate::i18n::Tr(lang.get()).connect_now(),
                                move || Palette::for_dark(dark.get()).primary,
                                rgb(0xffffff),
                                None,
                                move || st_go2.connect_direct_form(),
                            ))
                    },
                ))
                // Live-filtered device sections (re-renders independently from search/direct inputs)
                .child(dynamic(move || {
                    let pal = Palette::for_dark(st_lists.dark_mode.get());
                    device_sections(st_lists.clone(), pal)
                })),
        )
}

fn device_sections(st: AppState, pal: Palette) -> impl IntoElement {
    let tr = st.tr();
    let signed_in = st.is_signed_in();
    let cfg = st.get_config();
    let query = st.search_query.get().trim().to_ascii_lowercase();
    let open_sessions = st.sessions.get();

    let saved_filtered: Vec<_> = cfg
        .saved_devices
        .iter()
        .filter(|d| d.matches_query(&query))
        .cloned()
        .collect();

    let devices_filtered: Vec<_> = st
        .devices
        .get()
        .into_iter()
        .filter(|d| {
            query.is_empty()
                || d.name.to_ascii_lowercase().contains(&query)
                || d.os.to_ascii_lowercase().contains(&query)
                || d.lan_addrs
                    .iter()
                    .any(|a| a.to_ascii_lowercase().contains(&query))
        })
        .collect();

    let lan_filtered: Vec<_> = st
        .lan_peers
        .get()
        .into_iter()
        .filter(|p| p.device_id != cfg.device_id)
        .filter(|p| {
            query.is_empty()
                || p.name.to_ascii_lowercase().contains(&query)
                || p.ip.to_ascii_lowercase().contains(&query)
                || p.os.to_ascii_lowercase().contains(&query)
        })
        .collect();

    let has_any =
        !saved_filtered.is_empty() || !devices_filtered.is_empty() || !lan_filtered.is_empty();

    view()
        .gap_4()
        // Section 1: Favorites & Recent
        .children((!saved_filtered.is_empty()).then(|| {
            let total = saved_filtered.len();
            let rows: Vec<_> = saved_filtered
                .into_iter()
                .enumerate()
                .map(|(idx, dev)| {
                    let is_last = idx + 1 == total;
                    let existing_id = open_sessions
                        .iter()
                        .find(|s| s.target_key == dev.key)
                        .map(|s| s.id);
                    let st_conn = st.clone();
                    let st_fav = st.clone();
                    let st_rm = st.clone();
                    let key_fav = dev.key.clone();
                    let key_rm = dev.key.clone();
                    let name = dev.alias.clone().unwrap_or_else(|| dev.name.clone());
                    let subtitle = match &dev.kind {
                        SavedDeviceKind::DirectLan { ip, port, .. } => {
                            format!("{} · {ip}:{port}", tr.format_os(&dev.os))
                        }
                        SavedDeviceKind::Relay { .. } => {
                            format!("{} · {}", tr.format_os(&dev.os), tr.badge_relay())
                        }
                    };
                    let dev_kind = dev.kind.clone();
                    let dev_name = name.clone();
                    let dev_os = dev.os.clone();
                    let dev_key = dev.key.clone();

                    device_row(
                        name,
                        subtitle,
                        vec![if matches!(dev.kind, SavedDeviceKind::DirectLan { .. }) {
                            (tr.badge_lan().to_string(), pal.badge_bg, pal.primary)
                        } else {
                            (tr.badge_relay().to_string(), pal.badge_bg, pal.muted)
                        }],
                        dev.favorite,
                        existing_id,
                        is_last,
                        tr,
                        pal,
                        Some(Box::new(move || {
                            st_fav.update_config(|c| {
                                c.toggle_favorite(&key_fav);
                            });
                            st_fav.save_config();
                        })),
                        Some(Box::new(move || {
                            st_rm.update_config(|c| c.remove_saved_device(&key_rm));
                            st_rm.save_config();
                        })),
                        move || {
                            if let Some(sid) = existing_id {
                                st_conn.active_tab.set(Some(sid));
                                return;
                            }
                            match &dev_kind {
                                SavedDeviceKind::Relay { device_id } => {
                                    st_conn.connect_relay(
                                        device_id.clone(),
                                        dev_name.clone(),
                                        dev_os.clone(),
                                    );
                                }
                                SavedDeviceKind::DirectLan { ip, port, pin } => {
                                    let saved_pin = if !pin.is_empty() {
                                        pin.clone()
                                    } else {
                                        st_conn
                                            .remembered_lan_pins
                                            .borrow()
                                            .get(&dev_key)
                                            .cloned()
                                            .unwrap_or_default()
                                    };
                                    if saved_pin.is_empty() {
                                        st_conn.direct_ip.set(format!("{ip}:{port}"));
                                        st_conn.direct_pin.set(String::new());
                                        st_conn.direct_open.set(true);
                                    } else {
                                        st_conn.connect_lan(
                                            ip.clone(),
                                            *port,
                                            saved_pin,
                                            Some(dev_name.clone()),
                                        );
                                    }
                                }
                            }
                        },
                    )
                })
                .collect();
            section_block(tr.section_recent_favorites(), rows, pal)
        }))
        // Section 2: My Online Relay Devices
        .children((!devices_filtered.is_empty()).then(|| {
            let total = devices_filtered.len();
            let rows: Vec<_> = devices_filtered
                .into_iter()
                .enumerate()
                .map(|(idx, dev)| {
                    let is_last = idx + 1 == total;
                    let is_self = dev.device_id == cfg.device_id;
                    let key = format!("relay:{}", dev.device_id);
                    let existing_id = open_sessions
                        .iter()
                        .find(|s| s.target_key == key)
                        .map(|s| s.id);
                    let mut badges = Vec::new();
                    if is_self {
                        badges.push((tr.this_pc_badge().to_string(), pal.badge_bg, pal.primary));
                    }
                    if dev.online {
                        badges.push((
                            tr.badge_online().to_string(),
                            rgb(0x16a34a).opacity(0.15),
                            pal.success,
                        ));
                    } else {
                        badges.push((tr.badge_offline().to_string(), pal.badge_bg, pal.muted));
                    }
                    let subtitle = tr.format_device_lan_summary(&dev.os, &dev.lan_addrs);
                    let st_conn = st.clone();
                    let dev_id = dev.device_id.clone();
                    let dev_name = dev.name.clone();
                    let dev_os = dev.os.clone();
                    device_row(
                        dev.name,
                        subtitle,
                        badges,
                        false,
                        existing_id,
                        is_last,
                        tr,
                        pal,
                        None,
                        None,
                        move || {
                            if let Some(sid) = existing_id {
                                st_conn.active_tab.set(Some(sid));
                            } else {
                                st_conn.connect_relay(
                                    dev_id.clone(),
                                    dev_name.clone(),
                                    dev_os.clone(),
                                );
                            }
                        },
                    )
                })
                .collect();
            section_block(tr.section_my_devices(), rows, pal)
        }))
        // Section 3: LAN Discovered Peers
        .children((!lan_filtered.is_empty()).then(|| {
            let total = lan_filtered.len();
            let rows: Vec<_> = lan_filtered
                .into_iter()
                .enumerate()
                .map(|(idx, peer)| {
                    let is_last = idx + 1 == total;
                    let key = format!("lan:{}:{}", peer.ip, peer.direct_port);
                    let existing_id = open_sessions
                        .iter()
                        .find(|s| s.target_key == key)
                        .map(|s| s.id);
                    let saved_pin = st.remembered_lan_pins.borrow().get(&key).cloned();
                    let pin_badge = if !peer.pin_configured {
                        (
                            tr.badge_pin_unset().to_string(),
                            rgb(0xf59e0b).opacity(0.18),
                            pal.warning,
                        )
                    } else if saved_pin.is_some() {
                        (
                            tr.badge_pin_saved().to_string(),
                            rgb(0x16a34a).opacity(0.15),
                            pal.success,
                        )
                    } else {
                        (
                            tr.badge_pin_needed().to_string(),
                            pal.badge_bg,
                            pal.primary,
                        )
                    };
                    let subtitle = format!(
                        "{} · {}:{}",
                        tr.format_os(&peer.os),
                        peer.ip,
                        peer.direct_port
                    );
                    let st_conn = st.clone();
                    let ip = peer.ip.clone();
                    let port = peer.direct_port;
                    let name = peer.name.clone();
                    let pin_ok = peer.pin_configured;
                    device_row(
                        peer.name,
                        subtitle,
                        vec![
                            (tr.badge_lan().to_string(), pal.badge_bg, pal.primary),
                            pin_badge,
                        ],
                        false,
                        existing_id,
                        is_last,
                        tr,
                        pal,
                        None,
                        None,
                        move || {
                            if let Some(sid) = existing_id {
                                st_conn.active_tab.set(Some(sid));
                                return;
                            }
                            if !pin_ok {
                                st_conn.show_toast(
                                    "被控端未设置局域网 PIN，请先在被控端「设置」中配置 PIN 码",
                                );
                                return;
                            }
                            if let Some(pin) = saved_pin.clone() {
                                st_conn.connect_lan(ip.clone(), port, pin, Some(name.clone()));
                            } else {
                                st_conn.direct_ip.set(format!("{ip}:{port}"));
                                st_conn.direct_pin.set(String::new());
                                st_conn.direct_open.set(true);
                            }
                        },
                    )
                })
                .collect();
            section_block(tr.section_lan_devices(), rows, pal)
        }))
        // Empty state
        .children((!has_any).then(|| {
            view()
                .p(px(28.0))
                .rounded(px(14.0))
                .bg(pal.surface)
                .border_1()
                .border_color(pal.border)
                .items_center()
                .gap_2()
                .child(icon_view(Icon::Wifi, 28.0, pal.muted_hex))
                .child(
                    text(if query.is_empty() {
                        tr.empty_devices_title()
                    } else {
                        tr.no_search_matches()
                    })
                    .text_size(px(15.0))
                    .font_weight(WEIGHT_HEADING)
                    .text_color(pal.fg),
                )
                .child(
                    text(if signed_in {
                        tr.empty_devices_hint()
                    } else {
                        tr.empty_lan_hint()
                    })
                    .text_size(px(13.0))
                    .text_color(pal.muted),
                )
        }))
}

fn host_hero_card(st: AppState, pal: Palette) -> impl IntoElement {
    let tr = st.tr();
    let cfg = st.get_config();
    let running = st.host_running.get();
    let status = st.host_status.get();
    let svc_running = st.service_running.get();
    let copied = st.copied_lan.get();
    let addrs = st.local_lan_addrs.get();

    let (port, relay_online, active_n) = match status {
        HostStatus::Running {
            direct_port,
            relay_connected,
            active_sessions,
        } => (direct_port, relay_connected, active_sessions),
        HostStatus::Stopped => (cfg.direct_port, false, 0),
    };
    let primary_lan = addrs
        .first()
        .map(|ip| format!("{ip}:{port}"))
        .unwrap_or_else(|| format!("127.0.0.1:{port}"));
    let pin_configured = cfg
        .direct_token
        .as_deref()
        .is_some_and(|t| !t.trim().is_empty());

    let st_toggle = st.clone();
    let st_copy = st.clone();
    let st_pin = st.clone();
    let copy_addr = primary_lan.clone();

    view()
        .p(px(16.0))
        .rounded(px(14.0))
        .bg(pal.surface)
        .border_1()
        .border_color(pal.border)
        .shadow_xs()
        .gap_3()
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    view()
                        .gap_1()
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(
                                    view().size(px(9.0)).rounded(px(999.0)).bg(if running {
                                        if relay_online {
                                            pal.success
                                        } else {
                                            pal.warning
                                        }
                                    } else {
                                        pal.muted
                                    }),
                                )
                                .child(
                                    text(cfg.device_name.clone())
                                        .text_size(px(16.0))
                                        .font_weight(WEIGHT_HEADING)
                                        .text_color(pal.fg),
                                )
                                .children((active_n > 0).then(|| {
                                    badge(
                                        tr.active_sessions_count(active_n),
                                        rgb(0x2563eb).opacity(0.15),
                                        pal.primary,
                                    )
                                })),
                        )
                        .child(
                            text(if svc_running {
                                tr.service_active_badge()
                            } else if running && relay_online {
                                tr.host_running_online()
                            } else if running {
                                tr.host_running_lan_only()
                            } else {
                                tr.host_stopped()
                            })
                            .text_size(px(12.5))
                            .text_color(pal.muted),
                        ),
                )
                .child(toggle_row(
                    tr.allow_remote_control(),
                    None,
                    running,
                    pal,
                    move |next| st_toggle.toggle_host(next),
                )),
        )
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    text(format!("{}：{primary_lan}", tr.lan_address_label()))
                        .text_size(px(12.5))
                        .text_color(pal.muted),
                )
                .child(action_btn(
                    if copied { tr.copied() } else { tr.copy() },
                    pal.surface_alt,
                    pal.fg,
                    Some(pal.border),
                    move || {
                        let _ = set_clipboard_text(copy_addr.clone());
                        st_copy.copied_lan.set(true);
                        let sig = st_copy.copied_lan;
                        st_copy.app_owner.run(|| {
                            spawn(async move {
                                timer(std::time::Duration::from_secs(2)).await;
                                sig.set(false);
                            });
                        });
                    },
                ))
                .children((running && !pin_configured).then(|| {
                    action_btn(
                        tr.no_lan_pin_cta(),
                        rgb(0xf59e0b).opacity(0.16),
                        pal.warning,
                        None,
                        move || st_pin.settings_open.set(true),
                    )
                })),
        )
}

fn section_block(
    title: &'static str,
    rows: Vec<impl IntoElement>,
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
                .rounded(px(12.0))
                .bg(pal.surface)
                .border_1()
                .border_color(pal.border)
                .shadow_xs()
                .overflow_hidden()
                .children(rows),
        )
}

#[allow(clippy::too_many_arguments)]
fn device_row(
    name: String,
    subtitle: String,
    badges: Vec<(String, Rgba, Rgba)>,
    favorite: bool,
    existing_tab_id: Option<u64>,
    is_last: bool,
    tr: crate::i18n::Tr,
    pal: Palette,
    on_fav: Option<Box<dyn Fn()>>,
    on_remove: Option<Box<dyn Fn()>>,
    on_connect: impl Fn() + 'static,
) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_3()
        .px(px(14.0))
        .py(px(11.0))
        .when(!is_last, |v| v.border_b_1().border_color(pal.border))
        .hover(move |s| s.bg(pal.hover_surface))
        .child(
            view()
                .flex_1()
                .gap(px(3.0))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(icon_view(Icon::Monitor, 16.0, pal.muted_hex))
                        .child(
                            text(name)
                                .text_size(px(14.0))
                                .font_weight(WEIGHT_HEADING)
                                .text_color(pal.fg),
                        )
                        .children(badges.into_iter().map(|(l, bg, fg)| badge(l, bg, fg))),
                )
                .child(text(subtitle).text_size(px(12.0)).text_color(pal.muted)),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .children(on_fav.map(|cb| {
                    icon_btn(
                        if favorite { Icon::StarFilled } else { Icon::Star },
                        15.0,
                        if favorite { "#f59e0b" } else { pal.muted_hex },
                        pal.surface_alt,
                        Some(tr.tip_favorite()),
                        move || cb(),
                    )
                }))
                .children(on_remove.map(|cb| {
                    icon_btn(
                        Icon::Trash,
                        14.0,
                        pal.muted_hex,
                        pal.danger_bg,
                        Some(tr.tip_remove_history()),
                        move || cb(),
                    )
                }))
                .child(action_btn(
                    if existing_tab_id.is_some() {
                        tr.switch_to_tab()
                    } else {
                        tr.connect()
                    },
                    pal.primary,
                    pal.primary_fg,
                    None,
                    on_connect,
                )),
        )
}
