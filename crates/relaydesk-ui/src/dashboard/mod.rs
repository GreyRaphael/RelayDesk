use crate::icons::{Icon, icon_view};
use crate::state::AppState;
use crate::theme::{
    ADAPTIVE_HOVER_SURFACE, Palette, WEIGHT_HEADING, action_btn, badge, icon_btn, is_mobile,
    labeled_field, styled_input, tip, toggle_row,
};
use nsh_core::prelude::*;
use relaydesk_core::{HostStatus, config::SavedDeviceKind};

/// Cross-platform modal prompt state for LAN peer PIN entry and local host PIN editing
/// (replaces `alert_dialog().input(...)`, which Linux GTK 4 does not render).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PinPrompt {
    ConnectLan {
        ip: String,
        port: u16,
        name: String,
        os: String,
    },
    EditLocal,
}

#[derive(Clone)]
pub(crate) struct PinPromptState {
    pub(super) prompt: Signal<Option<PinPrompt>>,
    pub(super) open_sig: Signal<bool>,
    pub(super) input: Signal<String>,
    pub(super) error: Signal<Option<String>>,
}

impl PinPromptState {
    pub(crate) fn new(open_sig: Signal<bool>) -> Self {
        Self {
            prompt: signal(None),
            open_sig,
            input: signal(String::new()),
            error: signal(None),
        }
    }

    pub(crate) fn dismiss(&self) -> bool {
        if self.prompt.get_untracked().is_some() {
            self.close();
            true
        } else {
            false
        }
    }

    pub(super) fn open_connect_lan(&self, ip: String, port: u16, name: String, os: String) {
        self.input.set(String::new());
        self.error.set(None);
        self.prompt
            .set(Some(PinPrompt::ConnectLan { ip, port, name, os }));
        self.open_sig.set(true);
    }

    pub(super) fn open_edit_local(&self, current: String) {
        self.input.set(current);
        self.error.set(None);
        self.prompt.set(Some(PinPrompt::EditLocal));
        self.open_sig.set(true);
    }

    pub(super) fn close(&self) {
        self.prompt.set(None);
        self.open_sig.set(false);
        self.error.set(None);
        self.input.set(String::new());
    }

    pub(super) fn submit(&self, st: &AppState) {
        let Some(kind) = self.prompt.get_untracked() else {
            return;
        };
        let tr = crate::i18n::Tr(st.language.get_untracked());
        match kind {
            PinPrompt::ConnectLan { ip, port, name, os } => {
                let pin = self.input.get_untracked().trim().to_string();
                if pin.is_empty() {
                    self.error.set(Some(
                        tr.pick("请输入对方 PIN 码", "Please enter the host PIN")
                            .to_string(),
                    ));
                    return;
                }
                self.close();
                st.connect_lan_with_os(ip, port, pin, Some(name), Some(os));
            }
            PinPrompt::EditLocal => {
                let val = self.input.get_untracked();
                self.close();
                if st.set_lan_pin(val.clone()) {
                    if val.trim().is_empty() {
                        st.show_toast(tr.pick("已清空局域网 PIN", "LAN PIN cleared"));
                    } else {
                        st.show_toast(tr.pick("局域网 PIN 已保存", "LAN PIN saved"));
                    }
                }
            }
        }
    }
}

/// Main Devices Dashboard (default entry for instant LAN & host readiness) or Relay Sign-In Card.
pub fn dashboard_view(st: AppState) -> impl IntoElement {
    let st_cond = st.clone();
    let st_login = st.clone();
    let st_dash = st.clone();
    when(
        move || st_cond.show_login.get(),
        move || login_card(st_login.clone()),
    )
    .otherwise(move || devices_dashboard(st_dash.clone()))
}

mod login;
mod pin_modal;
#[cfg(test)]
mod tests;

use login::login_card;
pub(crate) use pin_modal::pin_prompt_modal;
#[derive(Clone)]
pub(super) struct HostCardUiState {
    owner: Owner,
    copied_lan: Signal<bool>,
    copied_pin: Signal<bool>,
    copied_lan_gen: std::rc::Rc<std::cell::Cell<u64>>,
    copied_pin_gen: std::rc::Rc<std::cell::Cell<u64>>,
    pin_revealed: Signal<bool>,
}

impl HostCardUiState {
    pub(super) fn new() -> Self {
        Self {
            owner: Owner::current(),
            copied_lan: signal(false),
            copied_pin: signal(false),
            copied_lan_gen: std::rc::Rc::new(std::cell::Cell::new(0)),
            copied_pin_gen: std::rc::Rc::new(std::cell::Cell::new(0)),
            pin_revealed: signal(false),
        }
    }
}

pub(super) fn devices_dashboard(st: AppState) -> impl IntoElement {
    let mobile = is_mobile();
    let dark = st.dark_mode;
    let lang = st.language;
    let pin_prompt = st.pin_prompt.clone();
    let host_ui = HostCardUiState::new();
    let direct_open = signal(false);
    let direct_ip = signal(String::new());
    let direct_pin = signal(String::new());

    let st_host = st.clone();
    let ps_host = pin_prompt.clone();
    let hu_host = host_ui.clone();
    let st_actions = st.clone();
    let st_dir_bar = st.clone();
    let st_lists = st.clone();
    let ps_lists = pin_prompt;

    view()
        .flex_1()
        .relative()
        .child(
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
                            let p = ps_host.clone();
                            let hu = hu_host.clone();
                            dynamic(move || {
                                let pal = Palette::for_dark(s.dark_mode.get());
                                host_hero_card(s.clone(), p.clone(), hu.clone(), pal)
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
                            let refreshing = st_actions.devices_loading.get()
                                || st_actions.lan_scanning.get();
                            let is_direct_open = direct_open.get();
                            let st_ref = st_actions.clone();
                            let st_sign_in_back = st_actions.clone();

                            view()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .justify_center()
                                        .gap(px(5.0))
                                        .px(px(11.0))
                                        .h(px(32.0))
                                        .rounded(px(8.0))
                                        .bg(pal.surface)
                                        .border_1()
                                        .border_color(pal.border)
                                        .cursor(Cursor::Pointer)
                                        .hover(|s| s.opacity(0.88))
                                        .active(|s| s.opacity(0.72))
                                        .tooltip(tip(tr.tip_refresh_all()))
                                        .role(AccessibilityRole::Button)
                                        .on_press(move |_: &PressEvent| {
                                            st_ref.refresh_all_devices()
                                        })
                                        .child(icon_view(Icon::Refresh, 13.5, pal.fg))
                                        .child(
                                            text(if refreshing { "..." } else { tr.refresh() })
                                                .text_size(px(13.0))
                                                .text_color(pal.fg),
                                        ),
                                )
                                .child(action_btn(
                                    tr.direct_connect_btn(),
                                    if is_direct_open { pal.primary } else { pal.surface },
                                    if is_direct_open { pal.primary_fg } else { pal.fg },
                                    Some(pal.border),
                                    move || direct_open.update(|v| *v = !*v),
                                ))
                                .children((!signed_in).then(|| {
                                    action_btn(
                                        tr.back_to_sign_in(),
                                        pal.surface,
                                        pal.primary,
                                        Some(pal.border),
                                        move || st_sign_in_back.open_relay_login(),
                                    )
                                }))
                        })),
                )
                // Collapsible LAN Direct IP:Port + PIN Bar (statically mounted while open)
                .child(when(
                    move || direct_open.get(),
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
                                    direct_ip,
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
                                    direct_pin,
                                    move || {
                                        crate::i18n::Tr(lang.get())
                                            .direct_pin_placeholder()
                                            .to_string()
                                    },
                                    true,
                                    dark,
                                )
                                .w(px(160.0))
                                .on_submit(move |_: &str| {
                                    if st_go1.connect_direct_input(
                                        &direct_ip.get_untracked(),
                                        &direct_pin.get_untracked(),
                                    ) {
                                        direct_open.set(false);
                                    }
                                }),
                            )
                            .child(action_btn(
                                move || crate::i18n::Tr(lang.get()).connect_now(),
                                move || Palette::for_dark(dark.get()).primary,
                                rgb(0xffffff),
                                None,
                                move || {
                                    if st_go2.connect_direct_input(
                                        &direct_ip.get_untracked(),
                                        &direct_pin.get_untracked(),
                                    ) {
                                        direct_open.set(false);
                                    }
                                },
                            ))
                    },
                ))
                // Live-filtered device sections (re-renders independently from search/direct inputs)
                .child(dynamic(move || {
                    let pal = Palette::for_dark(st_lists.dark_mode.get());
                    device_sections(st_lists.clone(), ps_lists.clone(), pal)
                })),
        ),
        )
}

fn device_sections(st: AppState, pin_prompt: PinPromptState, pal: Palette) -> impl IntoElement {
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

    let lan_all = st.lan_peers.get();
    let lan_filtered: Vec<_> = lan_all
        .iter()
        .filter(|p| p.device_id != cfg.device_id)
        .filter(|p| {
            query.is_empty()
                || p.name.to_ascii_lowercase().contains(&query)
                || p.ip.to_ascii_lowercase().contains(&query)
                || p.os.to_ascii_lowercase().contains(&query)
        })
        .cloned()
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
                    let display_os = if !dev.os.trim().is_empty() {
                        dev.os.clone()
                    } else if let SavedDeviceKind::DirectLan { ip, port, .. } = &dev.kind {
                        lan_all
                            .iter()
                            .find(|p| {
                                p.ip == *ip && p.direct_port == *port && !p.os.trim().is_empty()
                            })
                            .map(|p| p.os.clone())
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    let subtitle = match &dev.kind {
                        SavedDeviceKind::DirectLan { ip, port, .. } => {
                            format!("{} · {ip}:{port}", tr.format_os(&display_os))
                        }
                        SavedDeviceKind::Relay { .. } => {
                            format!("{} · {}", tr.format_os(&display_os), tr.badge_relay())
                        }
                    };
                    let dev_kind = dev.kind.clone();
                    let dev_name = name.clone();
                    let dev_os = display_os;
                    let dev_key = dev.key.clone();
                    let ps_saved = pin_prompt.clone();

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
                                        ps_saved.open_connect_lan(
                                            ip.clone(),
                                            *port,
                                            dev_name.clone(),
                                            dev_os.clone(),
                                        );
                                    } else {
                                        st_conn.connect_lan_with_os(
                                            ip.clone(),
                                            *port,
                                            saved_pin,
                                            Some(dev_name.clone()),
                                            Some(dev_os.clone()),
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
                    let peer_os = peer.os.clone();
                    let pin_ok = peer.pin_configured;
                    let ps_lan = pin_prompt.clone();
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
                                let tr_toast = crate::i18n::Tr(st_conn.language.get_untracked());
                                st_conn.show_toast(tr_toast.pick(
                                    "被控端未设置局域网 PIN，请先在被控端首页配置 PIN 码",
                                    "Remote host has no LAN PIN set; configure a PIN on its Devices page first",
                                ));
                                return;
                            }
                            if let Some(pin) = saved_pin.clone() {
                                st_conn.connect_lan_with_os(
                                    ip.clone(),
                                    port,
                                    pin,
                                    Some(name.clone()),
                                    Some(peer_os.clone()),
                                );
                            } else {
                                ps_lan.open_connect_lan(
                                    ip.clone(),
                                    port,
                                    name.clone(),
                                    peer_os.clone(),
                                );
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
                .child(icon_view(Icon::Wifi, 28.0, pal.muted))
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



pub(super) fn host_hero_card(
    st: AppState,
    pin_prompt: PinPromptState,
    host_ui: HostCardUiState,
    pal: Palette,
) -> impl IntoElement {
    let tr = st.tr();
    let cfg = st.get_config();
    let running = st.host_running.get();
    let status = st.host_status.get();
    let svc_running = st.service_running.get();
    let copied_lan = host_ui.copied_lan.get();
    let copied_pin = host_ui.copied_pin.get();
    let pin_revealed = host_ui.pin_revealed.get();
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
    let current_pin = cfg
        .direct_token
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string);

    let st_toggle = st.clone();
    let copy_addr = primary_lan.clone();
    let st_gen = st.clone();
    let ps_edit = pin_prompt;
    let edit_pin_default = current_pin.clone().unwrap_or_default();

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
                    {
                        let had_no_pin = current_pin.is_none();
                        let hu_toggle = host_ui.clone();
                        move |next| {
                            st_toggle.toggle_host(next);
                            if next
                                && had_no_pin
                                && st_toggle.get_config_untracked().direct_token.is_some()
                            {
                                hu_toggle.pin_revealed.set(true);
                            }
                        }
                    },
                )),
        )
        // Quick-share strip: LAN Address + inline PIN (generate / reveal / copy / edit without digging into Settings!)
        .child(
            view()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_3()
                .px(px(12.0))
                .py(px(8.0))
                .rounded(px(10.0))
                .bg(pal.surface_alt)
                .border_1()
                .border_color(pal.border)
                // LAN Address block
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .child(
                            text(format!("{}：{primary_lan}", tr.lan_address_label()))
                                .text_size(px(12.5))
                                .text_color(pal.fg),
                        )
                        .child(
                            icon_btn(
                                if copied_lan { Icon::Check } else { Icon::Copy },
                                14.0,
                                if copied_lan { pal.success } else { pal.muted },
                                pal.hover_surface,
                                Some(if copied_lan { tr.copied() } else { tr.copy() }),
                                {
                                    let hu_copy = host_ui.clone();
                                    move || {
                                        drop(set_clipboard_text(copy_addr.clone()));
                                        flash_copied(
                                            hu_copy.owner,
                                            hu_copy.copied_lan,
                                            &hu_copy.copied_lan_gen,
                                        );
                                    }
                                },
                            )
                            .test_id("host-copy-lan-btn"),
                        ),
                )
                .child(view().w(px(1.0)).h(px(18.0)).bg(pal.border))
                // Inline LAN PIN block
                .child(match current_pin {
                    Some(pin_val) => {
                        let hu_vis = host_ui.clone();
                        let hu_cpin = host_ui.clone();
                        let hu_regen = host_ui.clone();
                        let pin_copy = pin_val.clone();
                        let st_regen = st.clone();
                        let ps_ed = ps_edit.clone();
                        let def_val = edit_pin_default.clone();
                        let masked_or_plain = if pin_revealed {
                            pin_val
                        } else {
                            "••••••".to_string()
                        };
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_1()
                            .child(
                                text(format!("{}：{masked_or_plain}", tr.lan_pin_short()))
                                    .text_size(px(12.5))
                                    .text_color(pal.fg),
                            )
                            .child(icon_btn(
                                if pin_revealed {
                                    Icon::EyeOff
                                } else {
                                    Icon::Eye
                                },
                                14.0,
                                pal.muted,
                                pal.hover_surface,
                                Some(if pin_revealed {
                                    tr.hide_pin()
                                } else {
                                    tr.show_pin()
                                }),
                                move || hu_vis.pin_revealed.update(|v| *v = !*v),
                            ))
                            .child(
                                icon_btn(
                                    if copied_pin { Icon::Check } else { Icon::Copy },
                                    14.0,
                                    if copied_pin { pal.success } else { pal.muted },
                                    pal.hover_surface,
                                    Some(if copied_pin { tr.copied() } else { tr.copy() }),
                                    move || {
                                        drop(set_clipboard_text(pin_copy.clone()));
                                        flash_copied(
                                            hu_cpin.owner,
                                            hu_cpin.copied_pin,
                                            &hu_cpin.copied_pin_gen,
                                        );
                                    },
                                )
                                .test_id("host-copy-pin-btn"),
                            )
                            .child(icon_btn(
                                Icon::Edit,
                                14.0,
                                pal.muted,
                                pal.hover_surface,
                                Some(tr.edit_pin_btn()),
                                move || {
                                    ps_ed.open_edit_local(def_val.clone());
                                },
                            ))
                            .child(icon_btn(
                                Icon::Refresh,
                                14.0,
                                pal.muted,
                                pal.hover_surface,
                                Some(tr.regenerate_pin_btn()),
                                move || {
                                    let (pin, ok) = st_regen.generate_random_lan_pin_checked();
                                    if ok {
                                        hu_regen.pin_revealed.set(true);
                                        let tr = st_regen.tr();
                                        st_regen.show_toast(if tr.is_zh() {
                                            format!("已更新局域网访问 PIN：{pin}")
                                        } else {
                                            format!("LAN PIN updated: {pin}")
                                        });
                                    }
                                },
                            ))
                    }
                    None => {
                        let ps_ed = ps_edit.clone();
                        let hu_gen = host_ui.clone();
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                text(format!("{}：", tr.lan_pin_short()))
                                    .text_size(px(12.5))
                                    .text_color(pal.muted),
                            )
                            .child(badge(
                                tr.pin_not_set(),
                                rgb(0xf59e0b).opacity(0.16),
                                pal.warning,
                            ))
                            .child(action_btn(
                                tr.generate_pin_btn(),
                                pal.badge_bg,
                                pal.primary,
                                Some(pal.border),
                                move || {
                                    let (pin, ok) = st_gen.generate_random_lan_pin_checked();
                                    if ok {
                                        hu_gen.pin_revealed.set(true);
                                        let tr = st_gen.tr();
                                        st_gen.show_toast(if tr.is_zh() {
                                            format!("已生成局域网访问 PIN：{pin}")
                                        } else {
                                            format!("Generated LAN PIN: {pin}")
                                        });
                                    }
                                },
                            ))
                            .child(icon_btn(
                                Icon::Edit,
                                14.0,
                                pal.muted,
                                pal.hover_surface,
                                Some(tr.edit_pin_btn()),
                                move || {
                                    ps_ed.open_edit_local(String::new());
                                },
                            ))
                    }
                }),
        )
}

pub(super) fn flash_copied(
    owner: Owner,
    sig: Signal<bool>,
    gen_cell: &std::rc::Rc<std::cell::Cell<u64>>,
) {
    if !owner.is_live() {
        return;
    }
    let seq = gen_cell.get().wrapping_add(1);
    gen_cell.set(seq);
    sig.set(true);
    let gen_clone = std::rc::Rc::clone(gen_cell);
    owner.run(|| {
        set_timeout(std::time::Duration::from_secs(2), move || {
            if owner.is_live() && gen_clone.get() == seq {
                sig.set(false);
            }
        });
    });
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
                        .child(icon_view(Icon::Monitor, 16.0, pal.muted))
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
                        if favorite {
                            rgb(0xf59e0b)
                        } else {
                            pal.muted
                        },
                        pal.surface_alt,
                        Some(tr.tip_favorite()),
                        cb,
                    )
                }))
                .children(on_remove.map(|cb| {
                    icon_btn(
                        Icon::Trash,
                        14.0,
                        pal.muted,
                        pal.danger_bg,
                        Some(tr.tip_remove_history()),
                        cb,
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
