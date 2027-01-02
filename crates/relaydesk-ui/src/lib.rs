pub mod bridge;
pub mod dashboard;
pub mod i18n;
pub mod icons;
pub mod keymap;
pub mod mobile_controls;
pub mod session_view;
pub mod settings;
pub mod state;
pub mod theme;
pub mod video_renderer;

use crate::icons::{Icon, icon_view, tray_icon};
use crate::state::AppState;
use crate::theme::{Palette, WEIGHT_REGULAR, is_mobile, tip};
use nsh_core::{
    desktop::{CloseReason, MenuRole, WindowMode},
    element::desktop::{
        MenuItem, current_window, on_app_quit, quit, set_tray, tray,
        window as app_window,
    },
    prelude::*,
};
use std::cell::Cell;
use std::rc::Rc;

/// NSH native module declaration (`nsh.json` `"rust"`).
#[native_module("relaydesk/native")]
fn native(registry: &mut Registry) {
    registry.register::<RelayDeskApp>();
}

/// Root NSH application component shared across Windows, Linux, macOS, and Android.
/// On desktops, renders inside a native window with system tray support.
/// On Android, renders viewer-only directly in the native Android activity surface.
#[component]
pub fn RelayDeskApp() -> impl IntoElement {
    let st = AppState::init();
    let st_for_window = st.clone();

    // Sync RelayDesk's dark/light toggle to the native window chrome / Android status bar.
    let dark_sig = st.dark_mode;
    effect(move || {
        set_color_scheme(if dark_sig.get() {
            Appearance::Dark
        } else {
            Appearance::Light
        });
    });

    // Register graceful shutdown hook (especially important on Windows where `run_app` exits directly).
    let st_quit = st.clone();
    on_app_quit(move || {
        let s = st_quit.clone();
        async move {
            s.shutdown_all();
        }
    });

    let mut win_attrs = nsh_core::desktop::WindowAttributes::default();
    win_attrs.min_size = Some(Some(size(px(760.0), px(500.0))));
    win_attrs.close_on_press = Some(false);

    app_window()
        .id("main")
        .title("RelayDesk")
        .default_size(size(px(1160.0), px(740.0)))
        .restore_bounds(true)
        .attributes(win_attrs)
        .content(move || root_shell(st_for_window.clone()))
}

fn root_shell(st: AppState) -> impl IntoElement {
    let win = current_window();
    *st.main_window.borrow_mut() = Some(win.clone());

    // Desktop fullscreen state tracking shared by `on_close_press`, tray Quit, startup reset,
    // session fullscreen drive `effect`, and OS/WM `on_mode_change` reverse sync.
    let pre_fullscreen_mode = Rc::new(Cell::new(WindowMode::Normal));
    let last_fullscreen = Rc::new(Cell::new(false));
    let quitting = Rc::new(Cell::new(false));

    let exit_app = {
        let st_q = st.clone();
        let win_q = win.clone();
        let pre_fs_q = Rc::clone(&pre_fullscreen_mode);
        let last_fs_q = Rc::clone(&last_fullscreen);
        let quitting_q = Rc::clone(&quitting);
        Rc::new(move || {
            if quitting_q.replace(true) {
                return;
            }
            let active_fs = st_q.active_tab.get_untracked().is_some_and(|id| {
                st_q.sessions
                    .get_untracked()
                    .into_iter()
                    .find(|s| s.id == id)
                    .is_some_and(|s| s.fullscreen.get_untracked())
            });
            let current_is_fs = active_fs
                || last_fs_q.get()
                || win_q
                    .state()
                    .is_some_and(|s| s.mode == WindowMode::FullScreen);
            if current_is_fs {
                last_fs_q.set(false);
                win_q.set_mode(pre_fs_q.get());
                st_q.shutdown_all();
                let win_wait = win_q.clone();
                st_q.app_owner.run(|| {
                    spawn(async move {
                        for _ in 0..12 {
                            next_frame().await;
                            if win_wait
                                .state()
                                .is_none_or(|s| s.mode != WindowMode::FullScreen)
                            {
                                break;
                            }
                            timer(std::time::Duration::from_millis(16)).await;
                        }
                        quit();
                    });
                });
            } else {
                st_q.shutdown_all();
                quit();
            }
        })
    };

    // Desktop close-to-tray handling (always intercepts close press since `close_on_press` is false),
    // reopen wake, and second-instance forwarded CLI auto-connect.
    if !is_mobile() {
        let st_close = st.clone();
        let win_close = win.clone();
        let exit_close = Rc::clone(&exit_app);
        win.on_close_press(move |reason: CloseReason| {
            if reason != CloseReason::System
                && st_close.is_host_capable()
                && st_close.get_config_untracked().minimize_to_tray
            {
                win_close.hide();
            } else {
                exit_close();
            }
        });

        let win_reopen = win.clone();
        nsh_core::element::desktop::on_reopen(move || {
            win_reopen.show();
            win_reopen.focus();
        });

        let win_second = win.clone();
        let st_second = st.clone();
        spawn(async move {
            loop {
                let launch = next_second_instance().await;
                win_second.show();
                win_second.focus();
                if let Some(req) = crate::bridge::parse_auto_connect_args(&launch.args) {
                    st_second.apply_auto_connect(req);
                }
            }
        });
    }

    // Android hardware Back button unwinds overlays/panels before exiting the activity.
    if is_mobile() {
        let st_back = st.clone();
        on_back_press(move || handle_android_back(&st_back));
    }

    // Desktop-only native system tray integration.
    if !is_mobile() && st.is_host_capable() {
        let st_tray = st.clone();
        let win_tray = win.clone();
        let tray_icon_src = tray_icon();
        effect(move || {
            let tr = st_tray.tr();
            let running = st_tray.host_running.get();
            let win_click = win_tray.clone();
            let win_show = win_tray.clone();
            let st_host = st_tray.clone();
            let exit_tray = Rc::clone(&exit_app);

            set_tray(
                tray()
                    .icon(tray_icon_src.clone())
                    .tooltip(if running {
                        tr.pick("RelayDesk · 允许远程控制中", "RelayDesk · Host Active")
                    } else {
                        "RelayDesk"
                    })
                    .on_click(move |_| {
                        win_click.show();
                        win_click.focus();
                    })
                    .menu([
                        MenuItem::new(tr.pick("显示主窗口", "Show RelayDesk")).on_select(
                            move || {
                                win_show.show();
                                win_show.focus();
                            },
                        ),
                        MenuItem::new(if running {
                            tr.pick("停止远程控制", "Stop Remote Host")
                        } else {
                            tr.pick("允许远程控制", "Start Remote Host")
                        })
                        .on_select(move || {
                            let cur = st_host.host_running.get_untracked();
                            st_host.toggle_host(!cur);
                        }),
                        MenuItem::separator(),
                        MenuItem::role(MenuRole::Quit)
                            .label(tr.pick("退出 RelayDesk", "Quit RelayDesk"))
                            .on_select(move || {
                                exit_tray();
                            }),
                    ]),
            );
        });
        cleanup(|| set_tray(None));
    }

    let dark_sig = st.dark_mode;
    let st_top_cond = st.clone();
    let st_top_bar = st.clone();
    let st_dash = st.clone();
    let st_dash_hide = st.clone();
    let st_dash_a11y = st.clone();
    let st_sessions = st.clone();
    let st_each = st.clone();
    let st_toast = st.clone();

    // Keep desktop OS key-grab strictly synchronized to the active, focused, uncovered tab.
    // `root_shell` is the single owner of `set_key_grab` and only invokes the bridge when the
    // effective target tab ID changes, so opening/closing an inactive tab never churns the hook.
    if !is_mobile() {
        let win_grab = win.clone();
        let st_grab = st.clone();
        let last_grab_id = Rc::new(Cell::new(None::<u64>));
        effect(move || {
            let focused = win_grab.state().is_none_or(|s| s.focused);
            let settings_open = st_grab.settings_open.get();
            let active_id = st_grab.active_tab.get();
            let next_target = active_id.and_then(|id| {
                let tab = st_grab
                    .sessions
                    .get()
                    .into_iter()
                    .find(|s| s.id == id)?;
                tab.is_desktop_key_grab_eligible(settings_open, focused)
                    .then_some((tab.id, tab.handle))
            });
            let next_id = next_target.as_ref().map(|(id, _)| *id);
            if last_grab_id.replace(next_id) != next_id {
                st_grab
                    .bridge
                    .set_key_grab(next_target.map(|(_, handle)| handle));
            }
        });

        // One-shot startup guard: `win.state()` may be `None` during initial `root_shell` render.
        // If `restore_bounds(true)` opened the window in `FullScreen` without an active fullscreen
        // session tab, restore `WindowMode::Normal`.
        let startup_checked = Rc::new(Cell::new(false));
        let win_startup = win.clone();
        let st_startup = st.clone();
        let pre_fs_startup = Rc::clone(&pre_fullscreen_mode);
        let prev_os_mode = Rc::new(Cell::new(None::<WindowMode>));
        let prev_os_mode_init = Rc::clone(&prev_os_mode);
        effect(move || {
            if startup_checked.get() {
                return;
            }
            let Some(ws) = win_startup.state() else {
                return;
            };
            startup_checked.set(true);
            prev_os_mode_init.set(Some(ws.mode));
            let desired = st_startup.active_tab.get_untracked().is_some_and(|id| {
                st_startup
                    .sessions
                    .get_untracked()
                    .into_iter()
                    .find(|s| s.id == id)
                    .is_some_and(|s| s.fullscreen.get_untracked())
            });
            if ws.mode == WindowMode::FullScreen && !desired {
                pre_fs_startup.set(WindowMode::Normal);
                win_startup.set_mode(WindowMode::Normal);
            } else if ws.mode != WindowMode::FullScreen {
                pre_fs_startup.set(ws.mode);
            }
        });

        // Reverse-sync OS/WM-initiated fullscreen exit (e.g. Esc / macOS green button) back to
        // the active tab's `fullscreen` signal, and keep `pre_fullscreen_mode` updated outside
        // session fullscreen.
        let st_mode = st.clone();
        let pre_fs_mode = Rc::clone(&pre_fullscreen_mode);
        let last_fs_mode = Rc::clone(&last_fullscreen);
        win.on_mode_change(move |mode, _minimized| {
            let prev = prev_os_mode.replace(Some(mode));
            if mode != WindowMode::FullScreen {
                pre_fs_mode.set(mode);
                if prev == Some(WindowMode::FullScreen) && last_fs_mode.get() {
                    last_fs_mode.set(false);
                    if let Some(id) = st_mode.active_tab.get_untracked()
                        && let Some(tab) = st_mode
                            .sessions
                            .get_untracked()
                            .into_iter()
                            .find(|s| s.id == id)
                        {
                            tab.fullscreen.set(false);
                        }
                }
            }
        });

        // Drive desktop OS fullscreen from the active tab's `fullscreen` signal (edge-triggered
        // so normal OS maximize/resize is preserved). Closing a fullscreen tab restores the
        // pre-fullscreen mode (`Normal` or `Maximized`).
        let st_fs = st.clone();
        let win_fs = win.clone();
        let pre_fs_drive = Rc::clone(&pre_fullscreen_mode);
        let last_fs_drive = Rc::clone(&last_fullscreen);
        effect(move || {
            let desired = st_fs.active_tab.get().is_some_and(|id| {
                st_fs
                    .sessions
                    .get()
                    .into_iter()
                    .find(|s| s.id == id)
                    .is_some_and(|s| s.fullscreen.get())
            });
            if last_fs_drive.get() != desired {
                if desired {
                    if let Some(ws) = win_fs.state()
                        && ws.mode != WindowMode::FullScreen {
                            pre_fs_drive.set(ws.mode);
                        }
                    last_fs_drive.set(true);
                    win_fs.set_mode(WindowMode::FullScreen);
                } else {
                    last_fs_drive.set(false);
                    win_fs.set_mode(pre_fs_drive.get());
                }
            }
        });
    }

    let st_bg_dis = st.clone();
    let st_bg_a11y = st.clone();
    let st_root_up = st.clone();

    // Automatically dismiss any open dashboard PIN modal or device action menu when switching to
    // a session tab so a stale overlay never pops back up upon returning to Devices.
    let st_pin_tab = st.clone();
    effect(move || {
        if st_pin_tab.active_tab.get().is_some() {
            st_pin_tab.dismiss_device_menu();
            st_pin_tab.dismiss_pin_prompt();
        }
    });

    // Pause host video capture/streaming for background keepalive tabs and `TerminalMode::Full`,
    // and resume immediately when a tab becomes active with terminal not in Full mode.
    let st_pause = st.clone();
    effect(move || {
        let active_id = st_pause.active_tab.get();
        let sessions = st_pause.sessions.get();
        for tab in sessions {
            let _ = tab.term.terminal_mode.get();
            if tab.connected.get() {
                tab.sync_stream_paused(active_id);
            }
        }
    });

    // Fine-grained root layout: Dashboard and every open session stay mounted (hidden via
    // `display: none` when inactive) so switching tabs never tears down `gpu_view()` (`wgpu`
    // pipeline/textures & mobile virtual cursor) or `nsh_base::terminal()` scrollback/alt-screen.
    view()
        .flex_1()
        .bg(move || Palette::for_dark(dark_sig.get()).bg)
        .relative()
        // Window-wide mouse-up fallback so releasing a drag over toolbars/popovers/drawers/tabs
        // always releases the held remote mouse button cleanly.
        .on_mouse_up(move |ev: &MouseEvent| {
            if is_mobile() {
                return;
            }
            let Some(btn) = ev.button else {
                return;
            };
            let Some(active_id) = st_root_up.active_tab.get_untracked() else {
                return;
            };
            if let Some(tab) = st_root_up
                .sessions
                .get_untracked()
                .into_iter()
                .find(|s| s.id == active_id)
            {
                tab.release_desktop_mouse_button(btn);
            }
        })
        // Background shell disabled + hidden from accessibility while Settings drawer or PIN modal
        // is open so Tab traversal never escapes behind the dimmed backdrop onto `video_surface`.
        .child(
            view()
                .flex_1()
                .disabled(move || st_bg_dis.settings_open.get() || st_bg_dis.pin_prompt_open.get())
                .accessibility_elements_hidden(move || {
                    st_bg_a11y.settings_open.get() || st_bg_a11y.pin_prompt_open.get()
                })
                // 1. Top chrome bar (hidden during mobile remote session or desktop fullscreen/collapsed)
                .child(when(
                    move || {
                        let mobile = is_mobile();
                        let active_id = st_top_cond.active_tab.get();
                        let Some(id) = active_id else {
                            return true;
                        };
                        let sessions = st_top_cond.sessions.get();
                        !sessions
                            .iter()
                            .find(|s| s.id == id)
                            .is_some_and(|s| {
                                mobile || s.fullscreen.get() || s.toolbar_collapsed.get()
                            })
                    },
                    move || {
                        let st_b = st_top_bar.clone();
                        dynamic(move || {
                            let pal = Palette::for_dark(st_b.dark_mode.get());
                            top_chrome_bar(st_b.clone(), pal)
                        })
                    },
                ))
                // 2a. Persistent Dashboard (hidden while any session tab is active)
                .child(
                    view()
                        .flex_1()
                        .style_when(
                            move || st_dash_hide.active_tab.get().is_some(),
                            |s| s.hidden(),
                        )
                        .accessibility_elements_hidden(move || st_dash_a11y.active_tab.get().is_some())
                        .child(dashboard::dashboard_view(st_dash)),
                )
                // 2b. Keyed mounted sessions: added/removed strictly with `st.sessions`, hidden when inactive
                .child(each(
                    move || st_sessions.sessions.get(),
                    |s| s.id,
                    move |tab_sig, _| {
                        let tab = tab_sig.get_untracked();
                        let tid = tab.id;
                        let st_tab = st_each.clone();
                        let st_hide = st_each.clone();
                        let st_a11y = st_each.clone();
                        view()
                            .flex_1()
                            .style_when(
                                move || st_hide.active_tab.get() != Some(tid),
                                |s| s.hidden(),
                            )
                            .accessibility_elements_hidden(move || st_a11y.active_tab.get() != Some(tid))
                            .child(session_view::session_view(st_tab, tab))
                    },
                )),
        )
        // 3. Settings drawer overlay & lifted PIN prompt modal (covers top chrome bar too)
        .child(settings::settings_drawer(st.clone()))
        .child(dashboard::pin_prompt_modal(st.clone()))
        // 4. Isolated toast banner (clears mobile bottom safe-area & floating glass pill dock)
        .child(dynamic(move || {
            let mobile = is_mobile();
            st_toast.toast.get().map(|msg| {
                view()
                    .absolute()
                    .bottom(px(16.0))
                    .left(px(16.0))
                    .right(px(16.0))
                    .when(mobile, |v| v.pb_safe_area_plus(px(58.0)))
                    .items_center()
                    .pointer_events(PointerEvents::BoxNone)
                    .child(
                        view()
                            .px(px(14.0))
                            .py(px(8.0))
                            .rounded(px(999.0))
                            .bg(rgb(0x0f172a))
                            .border_1()
                            .border_color(rgb(0x334155))
                            .shadow_lg()
                            .child(
                                text(msg)
                                    .text_size(px(12.5))
                                    .text_color(rgb(0xf8fafc)),
                            ),
                    )
            })
        }))
}

fn handle_android_back(st: &AppState) -> bool {
    if st.settings_open.get_untracked() {
        st.close_settings();
        dismiss_keyboard();
        return true;
    }

    let Some(active_id) = st.active_tab.get_untracked() else {
        if st.show_login.get_untracked() {
            st.dismiss_login();
            dismiss_keyboard();
            return true;
        }
        if st.dismiss_device_menu() {
            return true;
        }
        if st.dismiss_pin_prompt() {
            dismiss_keyboard();
            return true;
        }
        return false;
    };

    let active_tab = st
        .sessions
        .get_untracked()
        .into_iter()
        .find(|s| s.id == active_id);
    let Some(tab) = active_tab else {
        st.active_tab.set(None);
        return true;
    };

    if tab.mode == relaydesk_proto::SessionMode::Terminal {
        dismiss_keyboard();
        st.active_tab.set(None);
        return true;
    }
    if tab.mode == relaydesk_proto::SessionMode::FileTransfer {
        if tab.files.action_menu_entry.get_untracked().is_some() {
            tab.files.action_menu_entry.set(None);
            return true;
        }
        if tab.files.renaming_path.get_untracked().is_some() {
            dismiss_keyboard();
            tab.files.renaming_path.set(None);
            tab.files.rename_text.set(String::new());
            return true;
        }
        if tab.files.show_mkdir.get_untracked() {
            dismiss_keyboard();
            tab.files.show_mkdir.set(false);
            tab.files.mkdir_text.set(String::new());
            return true;
        }
        dismiss_keyboard();
        st.active_tab.set(None);
        return true;
    }

    if matches!(
        tab.active_popover.get_untracked(),
        Some(
            crate::state::SessionPopover::MobileMore
                | crate::state::SessionPopover::MobileGestureHelp
        )
    ) {
        tab.active_popover.set(None);
        return true;
    }
    if tab.files.action_menu_entry.get_untracked().is_some() {
        tab.files.action_menu_entry.set(None);
        return true;
    }
    if tab.files.renaming_path.get_untracked().is_some() {
        dismiss_keyboard();
        tab.files.renaming_path.set(None);
        tab.files.rename_text.set(String::new());
        return true;
    }
    if tab.files.show_mkdir.get_untracked() {
        dismiss_keyboard();
        tab.files.show_mkdir.set(false);
        tab.files.mkdir_text.set(String::new());
        return true;
    }
    if tab.files.show_files.get_untracked() {
        dismiss_keyboard();
        mobile_controls::close_files_drawer(&tab);
        return true;
    }
    if tab.active_popover.get_untracked().is_some() {
        tab.active_popover.set(None);
        return true;
    }
    if tab.mobile.mobile_input_active.get_untracked() {
        mobile_controls::deactivate_mobile_input(&tab);
        return true;
    }
    if tab.term.terminal_mode.get_untracked() != crate::state::TerminalMode::Closed {
        dismiss_keyboard();
        tab.set_terminal_mode(crate::state::TerminalMode::Closed);
        return true;
    }

    st.active_tab.set(None);
    true
}

fn top_chrome_bar(st: AppState, pal: Palette) -> impl IntoElement {
    let tr = st.tr();
    let mobile = is_mobile();
    let active_id = st.active_tab.get();
    let sessions = st.sessions.get();

    let st_home = st.clone();
    let st_set = st.clone();

    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_2()
        .px(px(10.0))
        .when(mobile, |v| v.pt_safe_area_plus(px(6.0)).pb(px(6.0)))
        .when(!mobile, |v| v.h(px(44.0)))
        .bg(pal.surface)
        .border_b_1()
        .border_color(pal.border)
        // Left: Devices tab + open remote session tabs
        .child(
            scroll().horizontal().flex_1().child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .px(px(10.0))
                            .h(px(30.0))
                            .rounded(px(8.0))
                            .bg(if active_id.is_none() {
                                pal.badge_bg
                            } else {
                                pal.surface
                            })
                            .cursor(Cursor::Pointer)
                            .hover(move |s| {
                                s.bg(if active_id.is_none() {
                                    pal.badge_bg
                                } else {
                                    pal.hover_surface
                                })
                            })
                            .active(|s| s.opacity(0.75))
                            .role(AccessibilityRole::Tab)
                            .on_press(move |_: &PressEvent| st_home.active_tab.set(None))
                            .child(icon_view(
                                Icon::Monitor,
                                14.0,
                                if active_id.is_none() {
                                    pal.primary
                                } else {
                                    pal.muted
                                },
                            ))
                            .child(
                                text(tr.tab_devices())
                                    .text_size(px(13.0))
                                    .font_weight(WEIGHT_REGULAR)
                                    .text_color(if active_id.is_none() {
                                        pal.primary
                                    } else {
                                        pal.fg
                                    }),
                            ),
                    )
                    .children(sessions.into_iter().map(|s| {
                        let sid = s.id;
                        let is_act = active_id == Some(sid);
                        let st_sel = st.clone();
                        let st_cls = st.clone();
                        let title = s.title.get();
                        let conn = s.connected.get();
                        let mode_icon = match s.mode {
                            relaydesk_proto::SessionMode::Desktop => Icon::Monitor,
                            relaydesk_proto::SessionMode::Terminal => Icon::Terminal,
                            relaydesk_proto::SessionMode::FileTransfer => Icon::Folder,
                        };
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .pl(px(10.0))
                            .pr(px(6.0))
                            .h(px(30.0))
                            .rounded(px(8.0))
                            .bg(if is_act { pal.badge_bg } else { pal.surface_alt })
                            .border_1()
                            .border_color(if is_act { pal.primary } else { pal.border })
                            .cursor(Cursor::Pointer)
                            .hover(move |s| {
                                s.bg(if is_act {
                                    pal.badge_bg
                                } else {
                                    pal.hover_surface
                                })
                            })
                            .on_press(move |_: &PressEvent| st_sel.active_tab.set(Some(sid)))
                            .child(view().size(px(7.0)).rounded(px(999.0)).bg(if conn {
                                pal.success
                            } else {
                                pal.warning
                            }))
                            .child(icon_view(
                                mode_icon,
                                13.0,
                                if is_act { pal.primary } else { pal.muted },
                            ))
                            .child(
                                text(title)
                                    .text_size(px(12.5))
                                    .font_weight(WEIGHT_REGULAR)
                                    .text_color(pal.fg),
                            )
                            .child(
                                view()
                                    .size(px(20.0))
                                    .rounded(px(999.0))
                                    .items_center()
                                    .justify_center()
                                    .cursor(Cursor::Pointer)
                                    .hover(move |s| s.bg(pal.danger_bg))
                                    .active(|s| s.opacity(0.6))
                                    .tooltip(tip(tr.tip_close_tab()))
                                    .role(AccessibilityRole::Button)
                                    .on_press(move |_: &PressEvent| st_cls.close_session(sid))
                                    .child(icon_view(Icon::Close, 12.0, rgb(0xef4444))),
                            )
                    })),
            ),
        )
        // Right: Settings entry only (language & theme live in Settings)
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .px(px(9.0))
                .h(px(30.0))
                .rounded(px(8.0))
                .bg(pal.surface_alt)
                .border_1()
                .border_color(pal.border)
                .cursor(Cursor::Pointer)
                .hover(move |s| s.bg(pal.hover_surface))
                .active(|s| s.opacity(0.75))
                .tooltip(tip(tr.tip_open_settings()))
                .role(AccessibilityRole::Button)
                .label(tr.settings())
                .on_press(move |_: &PressEvent| {
                    if st_set.settings_open.get_untracked() {
                        st_set.close_settings();
                    } else {
                        st_set.settings_open.set(true);
                    }
                })
                .child(icon_view(Icon::Settings, 14.0, pal.fg))
                .children((!mobile).then(|| {
                    text(tr.settings())
                        .text_size(px(12.5))
                        .font_weight(WEIGHT_REGULAR)
                        .text_color(pal.fg)
                })),
        )
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use nsh_core::element::Os;
    use nsh_engine::{EngineConfig, Root};
    use nsh_testing::Headless;
    use relaydesk_core::config::AppConfig;

    static TEST_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    pub(crate) fn test_config_lock() -> std::sync::MutexGuard<'static, ()> {
        TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn reset_isolated_test_config_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "relaydesk-ui-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        AppConfig::set_app_data_dir_override(dir.clone());
        dir
    }

    #[test]
    fn headless_desktop_login_skip_settings_and_language_toggle() {
        let _guard = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        reset_isolated_test_config_dir("desktop");
        // Use `Root::of` directly because `RelayDeskApp` declares its own `app_window().id("main")`
        // (`windowed_root` wraps a second outer `"main"` window that shadows `window_state("main")`).
        let mut cfg = EngineConfig::new(Root::of::<RelayDeskApp>());
        cfg.environment.os = Os::Linux;
        let mut app = Headless::start(cfg).expect("headless NSH engine starts");
        // Opens straight to the clean Devices Dashboard (no first-launch login wall!).
        app.wait_for("局域网直连").expect("opens directly to LAN dashboard");
        app.wait_for("登录中继服务器")
            .expect("offers 1-click relay sign-in without blocking LAN");

        // Relay sign-in stays 1 click away, exposes collapsible SNI/TLS options, and returns cleanly
        app.press("登录中继服务器").expect("opens relay sign-in card");
        app.wait_for("登录并连接").expect("shows relay login submit button");
        app.press("高级网络选项（代理 / TLS SNI 伪装）")
            .expect("expands advanced network options");
        app.wait_for("TLS SNI 伪装域名（可选）")
            .expect("shows TLS SNI override input");
        let adv_texts = app.screen().texts();
        assert!(
            !adv_texts.iter().any(|t| t.contains("SHA-256")),
            "cert pin input should be hidden from GUI, got: {adv_texts:?}"
        );
        assert!(
            !adv_texts.iter().any(|t| t.contains("跳过 TLS 证书校验")),
            "skip-verify toggle should be hidden from GUI, got: {adv_texts:?}"
        );
        app.press("返回设备列表（局域网直连）")
            .expect("returns to devices dashboard");
        app.wait_for("局域网直连").expect("back on dashboard");
        app.wait_for("刷新").expect("unified refresh button visible");
        assert!(
            !app.screen().texts().contains(&"扫描局域网"),
            "redundant Scan LAN button must be merged into Refresh"
        );
        assert!(
            !app.screen()
                .texts()
                .iter()
                .any(|t| *t == "中文" || *t == "EN"),
            "top chrome bar must omit duplicate language toggle"
        );

        // Settings drawer has zero Save & Apply footer; all toggles apply immediately
        app.press("设置").expect("opens settings drawer");
        app.wait_for("应用设置").expect("shows settings title");
        app.wait_for("远程观看与外观")
            .expect("shows viewing & appearance section");
        app.wait_for("解码格式").expect("shows viewer decode format");
        app.wait_for("解码方式").expect("shows viewer decode mode");
        app.wait_for("仅硬解").expect("shows HW-only decode option");
        app.wait_for("仅软解").expect("shows SW-only decode option");
        assert!(
            app.screen()
                .texts()
                .iter()
                .any(|t| t.contains("本机解码：")),
            "Settings drawer must show local decode capability summary"
        );
        app.wait_for("关于").expect("shows About section");
        app.wait_for(concat!("v", env!("CARGO_PKG_VERSION")))
            .expect("shows current app version in About");
        app.wait_for("text:https://github.com/GreyRaphael/RelayDesk")
            .expect("shows repository URL in About");
        assert!(
            !app.screen().texts().contains(&"保存并应用"),
            "Settings drawer must omit redundant Save & Apply footer"
        );
        assert!(
            !app.screen()
                .texts()
                .iter()
                .any(|t| t.contains("局域网直连 PIN 码")),
            "duplicate LAN PIN input should be removed from Settings"
        );
        app.press("简体中文").expect("switches language to English");
        app.wait_for("Settings").expect("UI switches to English");
        app.wait_for("About")
            .expect("About section switches to English");
        assert!(
            !app.screen().texts().contains(&"Save & Apply"),
            "Settings drawer must omit Save & Apply footer in English too"
        );
        app.press("English").expect("switches back to Chinese");
        app.wait_for("应用设置").expect("UI switches back to Chinese");
        app.clear_commands();
        app.press("label:https://github.com/GreyRaphael/RelayDesk")
            .expect("clicks repository URL in About");
        assert!(
            app.screen().commands().iter().any(|(_, cmd)| matches!(
                cmd,
                nsh_core::Command::OpenUrl { url, .. }
                    if url == "https://github.com/GreyRaphael/RelayDesk"
            )),
            "clicking repository URL must emit Command::OpenUrl"
        );
        app.press("关闭").expect("closes settings drawer");

        // Verify streamlined desktop session toolbar: unified Display popover + centered collapse tab
        app.press("局域网直连").expect("opens direct connect form");
        app.wait_for("立即连接").expect("shows Connect button");
        app.type_text("输入对方 IP:端口（如 192.168.1.50:21121）", "127.0.0.1:1")
            .expect("types LAN target address");
        app.press("立即连接").expect("opens desktop remote session");
        app.wait_for("显示").expect("shows unified Display toolbar item");
        app.press("显示").expect("opens Display popover");
        app.wait_for("显示设置").expect("shows Display Settings header");
        app.wait_for("画面缩放").expect("shows Scale selector in Display popover");
        assert!(
            !app.screen().texts().contains(&"画质模式"),
            "Display popover must no longer duplicate Quality selector"
        );
        assert!(
            !app.screen().texts().contains(&"刷新画面"),
            "Display popover must no longer render removed Refresh Frame action"
        );
        app.press("收起顶部工具栏").expect("collapses desktop toolbar");
        app.wait_for("展开工具栏")
            .expect("shows centered top expand pull-tab when toolbar collapsed");
    }

    #[test]
    fn headless_android_is_viewer_only_without_host_controls() {
        let _guard = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        reset_isolated_test_config_dir("android");
        let mut cfg = EngineConfig::new(Root::of::<RelayDeskApp>());
        cfg.environment.os = Os::Android;
        let mut app = Headless::start(cfg).expect("headless Android engine starts");
        app.wait_for("刷新")
            .expect("opens directly to LAN dashboard on Android");

        app.press("设置").expect("opens Android settings drawer");
        app.wait_for("解码格式").expect("Android shows decode format");
        app.wait_for("解码方式").expect("Android shows decode mode");
        let settings_texts = app.screen().texts();
        assert!(
            !settings_texts.iter().any(|t| t.contains("画面编码")),
            "Android viewer must hide host encode setting; got: {settings_texts:?}"
        );
        app.press("关闭").expect("closes Android settings drawer");
        app.wait_for("刷新").expect("back on Android dashboard");

        let texts = app.screen().texts();
        assert!(
            !texts.iter().any(|t| *t == "中文" || *t == "EN"),
            "top chrome bar must omit duplicate language toggle on Android"
        );
        assert!(
            !texts.iter().any(|t| t.contains("允许远程控制")),
            "Android must be viewer-only and never render desktop host toggle; got: {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.contains("Windows 虚拟显示器")),
            "Android must never render Windows VDD controls"
        );

        // Regression test: tapping LAN Direct -> Connect runs inside a synchronous UI press
        // callback (outside a Tokio runtime guard) and must NOT panic when starting a viewer session.
        app.press("局域网直连").expect("opens LAN direct form");
        app.wait_for("立即连接").expect("shows Connect button");
        app.type_text("输入对方 IP:端口（如 192.168.1.50:21121）", "127.0.0.1:1")
            .expect("types LAN target address");
        app.press("立即连接").expect("starts viewer session without Tokio panic");

        // Starts in Input-Inactive Mouse Mode: floating glass pill dock active, bottom L/R
        // buttons hidden by default so Windows taskbar stays unobstructed, and live input off.
        app.wait_for("激活输入")
            .expect("shows RelayDesk floating glass pill dock");
        assert!(
            !app.screen().texts().contains(&"L"),
            "bottom L/R buttons must be hidden by default to avoid obstructing the Windows taskbar"
        );
        assert!(
            !app.screen()
                .texts().contains(&"输入已激活 · 点此唤起键盘"),
            "session must start in Input-Inactive state"
        );

        // Open Mouse Mode floating card and toggle optional bottom L/R buttons on
        app.press("鼠标模式设置").expect("opens Mouse Mode sheet");
        app.wait_for("鼠标模式").expect("shows Mouse Mode header");
        app.wait_for("显示右侧滚轮")
            .expect("shows right scroll wheel toggle");
        app.wait_for("显示底部左/右键")
            .expect("shows optional bottom L/R toggle");
        app.wait_for("双击并移动")
            .expect("shows double-tap drag gesture card");
        app.wait_for("三指垂直滑动")
            .expect("shows 3-finger wheel gesture card");
        app.press("显示底部左/右键")
            .expect("enables optional bottom L/R buttons");
        app.press("鼠标模式设置").expect("closes Mouse Mode sheet");
        app.wait_for("L")
            .expect("shows floating L button once enabled in Mouse Mode settings");

        // Switch to Input-Active state: focused shortcut strip + live Android IME + Fn -> F1..F12
        app.press("激活输入").expect("activates mobile input mode");
        app.wait_for("输入已激活 · 点此唤起键盘")
            .expect("shows tappable Input Active badge");
        app.wait_for("Ctrl").expect("shows Ctrl modifier");
        app.wait_for("Win").expect("shows Win modifier");
        app.wait_for("PageUp").expect("shows PageUp key");
        app.wait_for("PageDown").expect("shows PageDown key");
        app.wait_for("Ctrl+A").expect("shows Ctrl+A shortcut");
        app.wait_for("Ctrl+C").expect("shows Ctrl+C shortcut");
        app.wait_for("Ctrl+V").expect("shows Ctrl+V shortcut");
        app.press("Fn").expect("expands F1..F12 row");
        app.wait_for("F1").expect("shows F1 key");
        app.wait_for("F12").expect("shows F12 key");

        // Exit Input-Active state back to Input-Inactive Mouse Mode
        app.press("结束输入").expect("exits Input Active state");
        app.wait_for("L")
            .expect("returns to Input-Inactive Mouse Mode with enabled virtual buttons");

        // Verify Android More menu omits desktop-only TCP Tunnels and removed Refresh Frame
        app.press("更多操作").expect("opens mobile More sheet");
        app.wait_for("Ctrl+Alt+Del").expect("shows Ctrl+Alt+Del in More sheet");
        assert!(
            !app.screen().texts().iter().any(|t| *t == "隧道" || *t == "Tunnels"),
            "Android More sheet must omit desktop-only TCP Tunnels"
        );
        assert!(
            !app.screen().texts().contains(&"刷新画面"),
            "Android More sheet must omit removed Refresh Frame action"
        );
        app.press("更多操作").expect("closes mobile More sheet");

        // Open mobile native remote terminal: full-screen (no Split/Full toggle) + quick-key strip
        app.press("远程终端").expect("opens full-screen mobile terminal");
        app.wait_for("远程终端 (PTY)").expect("shows terminal header");
        app.wait_for("键盘").expect("shows explicit mobile terminal keyboard focus button");
        app.wait_for("↵").expect("shows mobile terminal Enter quick key");
        app.wait_for("Tab").expect("shows mobile terminal Tab quick key");
        app.wait_for("Ctrl+C")
            .expect("shows mobile terminal Ctrl+C quick key");
        app.wait_for("Ctrl+D")
            .expect("shows mobile terminal Ctrl+D quick key");
        app.wait_for("粘贴")
            .expect("shows mobile terminal Paste quick key");
        assert!(
            !app.screen()
                .texts()
                .iter()
                .any(|t| *t == "分屏" || *t == "全屏"),
            "mobile terminal must omit desktop-only Split/Full button"
        );
        app.press("关闭").expect("closes mobile terminal");
        app.wait_for("激活输入")
            .expect("restores RelayDesk floating glass pill dock after closing terminal");
    }

    #[test]
    fn headless_android_back_button_unwinds_layers_before_exit() {
        let _guard = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        reset_isolated_test_config_dir("android-back");
        let mut cfg = EngineConfig::new(Root::of::<RelayDeskApp>());
        cfg.environment.os = Os::Android;
        let mut app = Headless::start(cfg).expect("headless Android engine starts");
        app.wait_for("刷新").expect("opens dashboard");

        let back_requested = |app: &Headless| {
            app.screen()
                .commands()
                .iter()
                .any(|(_, cmd)| matches!(cmd, nsh_core::Command::Back))
        };

        // On dashboard with nothing open, returning `false` emits `Command::Back` so OS can exit.
        app.clear_commands();
        app.back().expect("dispatches Back on bare dashboard");
        assert!(
            back_requested(&app),
            "Back on bare dashboard must emit Command::Back"
        );

        // Settings drawer closes on Back without emitting Command::Back.
        app.press("设置").expect("opens settings drawer");
        app.wait_for("应用设置").expect("settings visible");
        app.clear_commands();
        app.back().expect("Back closes settings drawer");
        assert!(!back_requested(&app), "settings Back must be consumed");
        assert!(
            !app.screen().texts().contains(&"应用设置"),
            "settings drawer should close on Back"
        );

        // Relay sign-in screen returns to dashboard on Back instead of exiting the app.
        app.press("登录中继服务器").expect("opens relay sign-in card");
        app.wait_for("登录并连接").expect("relay sign-in visible");
        app.clear_commands();
        app.back().expect("Back closes relay sign-in card");
        assert!(!back_requested(&app), "login Back must be consumed");
        app.wait_for("刷新").expect("returned to LAN dashboard");

        // Enter a session and layer: More sheet -> Mobile input -> Terminal -> Files -> Dashboard.
        app.press("局域网直连").expect("opens LAN direct form");
        app.wait_for("立即连接").expect("shows Connect button");
        app.type_text("输入对方 IP:端口（如 192.168.1.50:21121）", "127.0.0.1:1")
            .expect("types LAN target address");
        app.press("立即连接").expect("opens session");
        app.wait_for("激活输入").expect("session dock visible");

        // More sheet closes before leaving session.
        app.press("更多操作").expect("opens More sheet");
        app.wait_for("Ctrl+Alt+Del").expect("More sheet visible");
        app.clear_commands();
        app.back().expect("Back closes More sheet");
        assert!(!back_requested(&app), "More sheet Back must be consumed");
        assert!(
            !app.screen().texts().contains(&"Ctrl+Alt+Del"),
            "More sheet should close on Back"
        );

        // Active mobile input closes before leaving session.
        app.press("激活输入").expect("activates mobile input");
        app.wait_for("输入已激活 · 点此唤起键盘")
            .expect("mobile input active");
        app.clear_commands();
        app.back().expect("Back exits mobile input");
        assert!(!back_requested(&app), "mobile input Back must be consumed");
        assert!(
            !app.screen()
                .texts().contains(&"输入已激活 · 点此唤起键盘"),
            "mobile input bar should close on Back"
        );

        // Terminal closes before leaving session.
        app.press("远程终端").expect("opens terminal");
        app.wait_for("远程终端 (PTY)").expect("terminal visible");
        app.clear_commands();
        app.back().expect("Back closes terminal");
        assert!(!back_requested(&app), "terminal Back must be consumed");
        app.wait_for("激活输入").expect("returns to session dock");

        // Files drawer closes before leaving session.
        app.press("远端文件").expect("opens files drawer");
        app.wait_for("新建").expect("files drawer visible");
        app.clear_commands();
        app.back().expect("Back closes files drawer");
        assert!(!back_requested(&app), "files drawer Back must be consumed");
        assert!(
            !app.screen().texts().contains(&"新建"),
            "files drawer should close on Back"
        );

        // Final Back inside session returns to dashboard.
        app.clear_commands();
        app.back().expect("Back returns to dashboard");
        assert!(!back_requested(&app), "session exit Back must be consumed");
        app.wait_for("刷新").expect("back on dashboard");
        app.clear_commands();
        app.back().expect("dispatches Back on dashboard after unwinding");
        assert!(
            back_requested(&app),
            "Back on bare dashboard after unwinding must emit Command::Back"
        );
    }

    #[test]
    fn headless_android_modifiers_overlays_and_disconnect_cleanup() {
        let _guard = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        reset_isolated_test_config_dir("android-cleanup");

        #[component]
        fn CleanupHarness() -> impl IntoElement {
            let st = AppState::init();
            st.connect_lan("127.0.0.1".to_string(), 1, "123456".to_string(), None);
            let tab = st.sessions.get_untracked()[0].clone();

            // 1. Virtual modifiers + Fn reset cleanly on `reset_mobile_input_state` (without dismissing keyboard).
            mobile_controls::activate_mobile_input(&tab);
            tab.mobile.virtual_ctrl.set(true);
            tab.mobile.virtual_alt.set(true);
            tab.mobile.virtual_shift.set(true);
            tab.mobile.virtual_meta.set(true);
            tab.mobile.mobile_keys_fn.set(true);
            mobile_controls::reset_mobile_input_state(&tab);
            assert!(!tab.mobile.mobile_input_active.get_untracked());
            assert!(!tab.mobile.mobile_keys_fn.get_untracked());
            assert!(!tab.mobile.virtual_ctrl.get_untracked());
            assert!(!tab.mobile.virtual_alt.get_untracked());
            assert!(!tab.mobile.virtual_shift.get_untracked());
            assert!(!tab.mobile.virtual_meta.get_untracked());

            // 2. Closing Files drawer clears `renaming_path` and `rename_text` so Back isn't swallowed.
            tab.files.show_files.set(true);
            tab.files.renaming_path.set(Some("/tmp/a.txt".to_string()));
            tab.files.rename_text.set("b.txt".to_string());
            mobile_controls::close_files_drawer(&tab);
            assert!(!tab.files.show_files.get_untracked());
            assert!(tab.files.renaming_path.get_untracked().is_none());
            assert!(tab.files.rename_text.get_untracked().is_empty());

            // 3. Disconnect clears every transient mobile overlay, input state, modifiers, and rename state.
            tab.mobile.mobile_input_active.set(true);
            tab.mobile.mobile_keys_fn.set(true);
            tab.mobile.virtual_ctrl.set(true);
            tab.active_popover
                .set(Some(crate::state::SessionPopover::MobileMore));
            tab.files.show_files.set(true);
            tab.term.terminal_mode.set(crate::state::TerminalMode::Full);
            tab.files.renaming_path.set(Some("/tmp/c.txt".to_string()));
            tab.files.rename_text.set("d.txt".to_string());
            mobile_controls::clear_mobile_overlays_on_disconnect(&tab);
            assert!(!tab.mobile.mobile_input_active.get_untracked());
            assert!(!tab.mobile.mobile_keys_fn.get_untracked());
            assert!(!tab.mobile.virtual_ctrl.get_untracked());
            assert!(tab.active_popover.get_untracked().is_none());
            assert!(!tab.files.show_files.get_untracked());
            assert_eq!(
                tab.term.terminal_mode.get_untracked(),
                crate::state::TerminalMode::Closed
            );
            assert!(tab.files.renaming_path.get_untracked().is_none());
            assert!(tab.files.rename_text.get_untracked().is_empty());

            // 4. `handle_android_back` closes `show_files` before covered `ConnInfo`/`Resolution`.
            tab.active_popover
                .set(Some(crate::state::SessionPopover::ConnInfo));
            tab.files.show_files.set(true);
            assert!(handle_android_back(&st));
            assert!(!tab.files.show_files.get_untracked());
            assert_eq!(
                tab.active_popover.get_untracked(),
                Some(crate::state::SessionPopover::ConnInfo)
            );
            assert!(handle_android_back(&st));
            assert!(tab.active_popover.get_untracked().is_none());

            // Verify conn-info popover doesn't leak over Files drawer or More sheet.
            tab.active_popover
                .set(Some(crate::state::SessionPopover::ConnInfo));
            tab.files.show_files.set(true);
            tab.disconnected.set(None);
            root_shell(st)
        }

        let mut cfg = EngineConfig::new(Root::of::<CleanupHarness>());
        cfg.environment.os = Os::Android;
        let mut app = Headless::start(cfg).expect("headless Android cleanup harness starts");
        app.wait_for("新建").expect("files drawer visible");
        assert!(
            !app.screen().texts().contains(&"连接详情"),
            "connection info popover must stay hidden behind Files drawer"
        );
    }

    #[test]
    fn headless_android_multi_monitor_switcher_selects_display() {
        use relaydesk_proto::DisplayInfo;

        let _guard = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        reset_isolated_test_config_dir("android-multimon");

        #[component]
        fn MultiMonHarness() -> impl IntoElement {
            let st = AppState::init();
            st.connect_lan("127.0.0.1".to_string(), 1, "123456".to_string(), None);
            let tab = st.sessions.get_untracked()[0].clone();
            tab.displays.set(vec![
                DisplayInfo {
                    index: 0,
                    name: "Display 1".to_string(),
                    width: 1920,
                    height: 1080,
                    x: 0,
                    y: 0,
                    primary: true,
                },
                DisplayInfo {
                    index: 1,
                    name: "Display 2".to_string(),
                    width: 2560,
                    height: 1440,
                    x: 1920,
                    y: 0,
                    primary: false,
                },
            ]);
            tab.active_display.set(0);
            tab.active_popover
                .set(Some(crate::state::SessionPopover::MobileMore));
            let active = tab.active_display;
            let active_pop = tab.active_popover;
            view()
                .flex_1()
                .child(root_shell(st))
                .child(dynamic(move || {
                    text(format!(
                        "__active={}__more={}",
                        active.get(),
                        active_pop.get() == Some(crate::state::SessionPopover::MobileMore)
                    ))
                }))
        }

        let mut cfg = EngineConfig::new(Root::of::<MultiMonHarness>());
        cfg.environment.os = Os::Android;
        let mut app = Headless::start(cfg).expect("headless Android multimon harness starts");
        app.wait_for("屏1").expect("monitor 1 pill visible");
        app.wait_for("屏2").expect("monitor 2 pill visible");
        app.press("mobile-display-1")
            .expect("press mobile monitor 2 button");
        app.wait_for("__active=1__more=false")
            .expect("active_display switches to 1 and closes more sheet");
    }

    #[test]
    fn headless_tab_switch_and_terminal_toggle_keep_sessions_mounted() {
        let _guard = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        reset_isolated_test_config_dir("keep-alive-tabs");
        // Use `Root::of` directly because `RelayDeskApp` declares its own `app_window().id("main")`
        // (`windowed_root` wraps a second outer `"main"` window that shadows `window_state("main")`).
        let mut cfg = EngineConfig::new(Root::of::<RelayDeskApp>());
        cfg.environment.os = Os::Linux;
        let mut app = Headless::start(cfg).expect("headless desktop engine starts");

        // Open Session A (127.0.0.1:1) and open its Display popover ("画面缩放").
        app.wait_for("局域网直连").expect("dashboard rendered");
        app.press("局域网直连").expect("opens direct connect form");
        app.type_text("输入对方 IP:端口（如 192.168.1.50:21121）", "127.0.0.1:1")
            .expect("types target A");
        app.press("立即连接").expect("opens session A");
        app.wait_for("显示").expect("session A toolbar visible");
        assert!(
            !app.screen().texts().contains(&"局域网直连"),
            "hidden dashboard text must not leak into active session screen"
        );
        app.press("显示").expect("opens Display popover in session A");
        app.wait_for("画面缩放").expect("Display popover visible in A");
        assert!(
            !app.screen().texts().contains(&"画质模式"),
            "quality mode selector should live only in Settings -> Video & Appearance"
        );

        // Switch to Dashboard: session A popover/toolbar hidden, dashboard visible.
        app.press("设备列表").expect("switches to dashboard");
        app.wait_for("局域网直连").expect("dashboard visible again");
        assert!(
            !app.screen().texts().contains(&"画面缩放"),
            "inactive session A popover must be hidden on dashboard"
        );
        assert!(
            !app.screen().texts().contains(&"断开"),
            "inactive session A toolbar must be hidden on dashboard"
        );

        // Open Session B (127.0.0.1:2): session A popover stays hidden.
        app.press("局域网直连").expect("opens direct connect form for B");
        app.wait_for("立即连接").expect("direct form visible for B");
        app.clear("id:direct-ip-input").expect("clears previous target input");
        app.type_text("id:direct-ip-input", "127.0.0.1:2")
            .expect("types target B");
        app.press("立即连接").expect("opens session B");
        app.wait_for("127.0.0.1:2").expect("session B visible");
        assert!(
            !app.screen().texts().contains(&"画面缩放"),
            "inactive session A popover must not leak into session B"
        );

        // Switch back to Session A: Display popover is still open (view remained mounted!).
        app.press("127.0.0.1:1").expect("switches back to session A");
        app.wait_for("画面缩放")
            .expect("session A stayed mounted with Display popover preserved");
        app.press("显示").expect("closes Display popover before toggling terminal");

        // Toggle Split <-> Full terminal while keeping video wrapper mounted (hidden in Full).
        app.press("终端").expect("opens Split terminal");
        app.wait_for("远程终端 (PTY)").expect("terminal header visible");
        app.press("全屏终端").expect("switches terminal to Full");
        app.wait_for("分屏模式").expect("shows Split toggle in Full mode");
        app.press("分屏模式").expect("returns terminal to Split");
        app.wait_for("全屏终端").expect("shows Full toggle in Split mode");
        app.wait_for("远程终端 (PTY)")
            .expect("terminal stays mounted across Split <-> Full");

        // Disconnect Session A: switches to Session B cleanly and removes A from screen.
        app.press("断开").expect("disconnects session A");
        app.wait_for("127.0.0.1:2").expect("switches to remaining session B");
        assert!(
            !app.screen().texts().contains(&"127.0.0.1:1"),
            "closed session A must be unmounted and removed from tab bar"
        );
    }

    #[test]
    fn headless_desktop_key_grab_gating_fullscreen_reset_and_settings_overlay() {
        let _guard = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        reset_isolated_test_config_dir("desktop-batch-b");

        // Use `Root::of` directly because `RelayDeskApp` declares its own `app_window().id("main")`
        // (`windowed_root` wraps a second outer `"main"` window that shadows `window_state("main")`).
        let mut cfg = EngineConfig::new(Root::of::<RelayDeskApp>());
        cfg.environment.os = Os::Linux;
        let mut app = Headless::start(cfg).expect("headless desktop engine starts");

        // Open Session A (127.0.0.1:1).
        app.wait_for("局域网直连").expect("dashboard rendered");
        app.press("局域网直连").expect("opens direct connect form");
        app.type_text("输入对方 IP:端口（如 192.168.1.50:21121）", "127.0.0.1:1")
            .expect("types target A");
        app.press("立即连接").expect("opens session A");
        app.wait_for("显示").expect("session A visible");

        // Verify fullscreen enters FullScreen and disconnecting resets OS window to Normal.
        app.press("全屏").expect("enters fullscreen in session A");
        app.wait_for("退出全屏").expect("fullscreen icon toggled");
        let fs_state = app
            .window_state("main")
            .expect("reads main window state in fullscreen");
        assert_eq!(fs_state.map(|s| s.mode), Some(WindowMode::FullScreen));

        app.press("断开").expect("disconnects fullscreen session A");
        app.wait_for("局域网直连").expect("returns to dashboard");
        let normal_state = app
            .window_state("main")
            .expect("reads main window state after close");
        assert_eq!(normal_state.map(|s| s.mode), Some(WindowMode::Normal));

        // Opening Settings drawer exposes quality mode selector in Video & Appearance.
        app.press("设置").expect("opens settings drawer");
        app.wait_for("应用设置").expect("settings drawer visible");
        app.wait_for("画质模式")
            .expect("quality preset row visible in Video & Appearance");
        app.wait_for("动态 1~8 Mbps · 30 fps")
            .expect("default AutoAbr detail shown");
        app.press("流畅").expect("selects Smooth quality preset");
        app.wait_for("固定 1.5 Mbps · 24 fps")
            .expect("Smooth detail shown immediately");
        app.press("高清").expect("selects High quality preset");
        app.wait_for("固定 8 Mbps · 60 fps")
            .expect("High detail shown immediately");
        app.press("关闭").expect("closes settings drawer");
        app.wait_for("局域网直连").expect("returned to dashboard");

        // Verify persisted quality preset applies to existing tabs and newly opened sessions.
        let mut cfg2 = EngineConfig::new(nsh_testing::windowed_root::<OverlayEligibilityHarness>());
        cfg2.environment.os = Os::Linux;
        let mut app2 = Headless::start(cfg2).expect("overlay eligibility harness starts");
        app2.wait_for("ok").expect("eligibility assertions passed");

        #[component]
        fn OverlayEligibilityHarness() -> impl IntoElement {
            use relaydesk_core::viewer::QualityPreset;
            let st = AppState::init();
            // Inherited persisted High preset from the Settings test above.
            assert_eq!(st.get_config_untracked().quality_preset, QualityPreset::High);
            st.connect_lan("127.0.0.1".to_string(), 10, "1".to_string(), None);
            st.connect_lan("127.0.0.1".to_string(), 20, "2".to_string(), None);
            let tabs = st.sessions.get_untracked();
            let a = tabs[0].clone();
            let b = tabs[1].clone();
            assert_eq!(a.quality_preset.get_untracked(), QualityPreset::High);
            assert_eq!(b.quality_preset.get_untracked(), QualityPreset::High);
            st.set_quality_preset(QualityPreset::Smooth);
            assert_eq!(a.quality_preset.get_untracked(), QualityPreset::Smooth);
            assert_eq!(b.quality_preset.get_untracked(), QualityPreset::Smooth);
            assert_eq!(st.active_tab.get_untracked(), Some(b.id));

            assert!(b.key_grab_enabled.get_untracked());
            // Before initial connection completes, grab & canvas focus stay blocked.
            assert!(!b.is_desktop_key_grab_eligible(false, true));
            assert!(!b.is_desktop_canvas_focus_eligible_untracked(false));
            b.connected.set(true);
            assert!(b.is_desktop_key_grab_eligible(false, true));
            assert!(!b.is_desktop_key_grab_eligible(false, false));
            assert!(!b.is_desktop_key_grab_eligible(true, true));
            assert!(b.is_desktop_canvas_focus_eligible_untracked(false));
            assert!(!b.is_desktop_canvas_focus_eligible_untracked(true));
            b.key_grab_enabled.set(false);
            assert!(!b.is_desktop_key_grab_eligible(false, true));
            b.key_grab_enabled.set(true);

            // Each blocking overlay/drawer/popover/Full/reconnect/disconnect disables grab & focus.
            b.files.show_files.set(true);
            assert!(!b.is_desktop_key_grab_eligible(false, true));
            assert!(!b.is_desktop_canvas_focus_eligible_untracked(false));
            b.files.show_files.set(false);
            for pop in [
                crate::state::SessionPopover::Tunnels,
                crate::state::SessionPopover::Resolution,
                crate::state::SessionPopover::ConnInfo,
            ] {
                b.active_popover.set(Some(pop));
                assert!(!b.is_desktop_key_grab_eligible(false, true));
                assert!(!b.is_desktop_canvas_focus_eligible_untracked(false));
                b.active_popover.set(None);
            }
            b.reconnecting.set(Some((1, 2, "drop".to_string())));
            assert!(!b.is_desktop_key_grab_eligible(false, true));
            assert!(!b.is_desktop_canvas_focus_eligible_untracked(false));
            b.reconnecting.set(None);
            b.term.terminal_mode.set(crate::state::TerminalMode::Split);
            assert!(b.is_desktop_key_grab_eligible(false, true));
            assert!(!b.is_desktop_canvas_focus_eligible_untracked(false));
            b.term.terminal_mode.set(crate::state::TerminalMode::Full);
            assert!(!b.is_desktop_key_grab_eligible(false, true));
            assert!(!b.is_desktop_canvas_focus_eligible_untracked(false));
            b.term.terminal_mode.set(crate::state::TerminalMode::Closed);
            b.disconnected.set(Some("lost".to_string()));
            assert!(!b.is_desktop_key_grab_eligible(false, true));
            assert!(!b.is_desktop_canvas_focus_eligible_untracked(false));
            b.disconnected.set(None);

            // Closing inactive tab A keeps active tab B intact.
            st.close_session(a.id);
            assert_eq!(st.active_tab.get_untracked(), Some(b.id));
            assert!(b.is_desktop_key_grab_eligible(false, true));
            text("ok")
        }
    }
}
