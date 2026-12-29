use crate::icons::{Icon, icon_view};
use crate::mobile_controls::close_files_drawer;
use crate::state::{AppState, SessionTab};
use crate::theme::{Palette, WEIGHT_HEADING, WEIGHT_REGULAR, action_btn, badge, icon_btn, is_mobile, styled_input, tip};
use nsh_base::alert_dialog;
use nsh_core::prelude::*;
use relaydesk_proto::{FileConflictPolicy, FileEntry};
use std::path::PathBuf;

fn tab_is_closed(tab: &SessionTab) -> bool {
    tab.closing.load(std::sync::atomic::Ordering::Acquire) || !tab.owner.is_live()
}

pub(super) fn files_drawer(st: AppState, tab: SessionTab, mobile: bool) -> AnyElement {
    let app_owner = st.app_owner;
    let dark = st.dark_mode;
    let lang = st.language;

    let st_drop = st.clone();
    let t_drop = tab.clone();
    let t_hdr = tab.clone();
    let t_path = tab.clone();
    let t_actions = tab.clone();
    let st_actions = st.clone();
    let st_mkdir = st.clone();
    let st_mkdir2 = st.clone();
    let t_mkdir = tab.clone();
    let t_mkdir2 = tab.clone();
    let t_mkdir_cond = tab.clone();
    let t_mkdir_cancel = tab.clone();
    let t_mkdir_esc = tab.clone();
    let t_rn_cond = tab.clone();
    let st_rn_bar = st.clone();
    let t_rn_bar = tab.clone();
    let t_entries = tab.clone();
    let t_xfers = tab.clone();
    let t_menu_cond = tab.clone();
    let t_menu = tab.clone();
    let st_menu = st.clone();

    let drawer_panel = view()
        .relative()
        .when(mobile, |v| v.w_full().max_w(px(460.0)))
        .when(!mobile, |v| v.w(px(380.0)))
        .h_full()
        .overflow_hidden()
        .pb(move || {
            if mobile {
                keyboard_height()
            } else {
                px(0.0)
            }
        })
        .bg(move || Palette::for_dark(dark.get()).surface)
        .border_l_1()
        .border_color(move || Palette::for_dark(dark.get()).border)
        .shadow_xl()
        .on_file_drop(move |ev: &FileDropEvent| {
            handle_file_drop(&st_drop, &t_drop, &ev.uris, false);
        })
        // Drawer header
        .child(dynamic(move || {
            let pal = Palette::for_dark(dark.get());
            let tr = crate::i18n::Tr(lang.get());
            let conflict = t_hdr.files.conflict_policy.get();
            let loading = t_hdr.files.files_loading.get();
            let entry_count = t_hdr.files.remote_entries.get().len();
            let t_conflict = t_hdr.clone();
            let t_close = t_hdr.clone();
            let conflict_label = match conflict {
                FileConflictPolicy::Rename => tr.pick("冲突: 重命名", "Conflict: Rename"),
                FileConflictPolicy::Overwrite => tr.pick("冲突: 覆盖", "Conflict: Overwrite"),
                FileConflictPolicy::Skip => tr.pick("冲突: 跳过", "Conflict: Skip"),
            };
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .px(px(14.0))
                .when(mobile, |v| v.pt_safe_area_plus(px(12.0)).pb(px(12.0)))
                .when(!mobile, |v| v.py(px(11.0)))
                .border_b_1()
                .border_color(pal.border)
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            view()
                                .size(px(28.0))
                                .rounded(px(8.0))
                                .bg(pal.badge_bg)
                                .items_center()
                                .justify_center()
                                .child(icon_view(Icon::Folder, 15.0, pal.primary)),
                        )
                        .child(
                            text(tr.remote_files_title())
                                .text_size(px(if mobile { 15.5 } else { 14.0 }))
                                .font_weight(WEIGHT_HEADING)
                                .text_color(pal.fg),
                        )
                        .children((!loading && entry_count > 0).then(|| {
                            badge(entry_count.to_string(), pal.badge_bg, pal.primary)
                        })),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            view()
                                .h(px(28.0))
                                .px(px(10.0))
                                .rounded(px(999.0))
                                .bg(pal.surface_alt)
                                .border_1()
                                .border_color(pal.border)
                                .items_center()
                                .justify_center()
                                .cursor(Cursor::Pointer)
                                .hover(move |s| s.bg(pal.hover_surface))
                                .active(|s| s.opacity(0.72))
                                .role(AccessibilityRole::Button)
                                .on_press(move |_: &PressEvent| {
                                    let next =
                                        match t_conflict.files.conflict_policy.get_untracked() {
                                            FileConflictPolicy::Rename => {
                                                FileConflictPolicy::Overwrite
                                            }
                                            FileConflictPolicy::Overwrite => {
                                                FileConflictPolicy::Skip
                                            }
                                            FileConflictPolicy::Skip => FileConflictPolicy::Rename,
                                        };
                                    t_conflict.files.conflict_policy.set(next);
                                })
                                .child(
                                    text(conflict_label)
                                        .text_size(px(11.5))
                                        .font_weight(WEIGHT_REGULAR)
                                        .text_color(pal.muted),
                                ),
                        )
                        .child(icon_btn(
                            Icon::Close,
                            16.0,
                            pal.muted,
                            pal.hover_surface,
                            Some(tr.close()),
                            move || close_files_drawer(&t_close),
                        )),
                )
        }))
        // Compact navigation pill + primary actions + collapsible inline mkdir / rename bars
        .child(
            view()
                .px(px(12.0))
                .py(px(10.0))
                .gap_2()
                .border_b_1()
                .border_color(move || Palette::for_dark(dark.get()).border)
                // Sleek single-line path pill: [↑]  …\current\path  [↻]
                .child(dynamic(move || {
                    let pal = Palette::for_dark(dark.get());
                    let tr = crate::i18n::Tr(lang.get());
                    let cur_path = t_path.files.remote_path.get();
                    let parent = t_path.files.remote_parent.get();
                    let loading = t_path.files.files_loading.get();
                    let t_up = t_path.clone();
                    let t_ref = t_path.clone();
                    let btn_sz = if mobile { 30.0 } else { 26.0 };
                    let display_path = if cur_path.is_empty() {
                        "/".to_string()
                    } else if cur_path
                        == relaydesk_core::file_transfer::WINDOWS_DRIVES_VIRTUAL_PATH
                    {
                        tr.pick("驱动器列表", "Drives").to_string()
                    } else {
                        cur_path
                    };

                    let up_btn = match parent {
                        Some(p) => view()
                            .size(px(btn_sz))
                            .rounded(px(7.0))
                            .items_center()
                            .justify_center()
                            .cursor(Cursor::Pointer)
                            .hover(move |s| s.bg(pal.hover_surface))
                            .active(|s| s.opacity(0.65))
                            .role(AccessibilityRole::Button)
                            .label(tr.file_parent_dir())
                            .when(!mobile, |v| v.tooltip(tip(tr.file_parent_dir())))
                            .on_press(move |_: &PressEvent| {
                                t_up.files.action_menu_entry.set(None);
                                t_up.files.files_loading.set(true);
                                t_up.handle.list_files(p.clone());
                            })
                            .child(icon_view(Icon::ArrowUp, 15.0, pal.fg)),
                        None => view()
                            .size(px(btn_sz))
                            .rounded(px(7.0))
                            .items_center()
                            .justify_center()
                            .opacity(0.32)
                            .child(icon_view(Icon::ArrowUp, 15.0, pal.muted)),
                    };

                    let refresh_btn = view()
                        .size(px(btn_sz))
                        .rounded(px(7.0))
                        .items_center()
                        .justify_center()
                        .cursor(Cursor::Pointer)
                        .hover(move |s| s.bg(pal.hover_surface))
                        .active(|s| s.opacity(0.65))
                        .role(AccessibilityRole::Button)
                        .label(tr.refresh())
                        .when(!mobile, |v| v.tooltip(tip(tr.refresh())))
                        .on_press(move |_: &PressEvent| {
                            t_ref.files.action_menu_entry.set(None);
                            t_ref.files.files_loading.set(true);
                            t_ref
                                .handle
                                .list_files(t_ref.files.remote_path.get_untracked());
                        })
                        .child(icon_view(
                            Icon::Refresh,
                            14.0,
                            if loading { pal.primary } else { pal.muted },
                        ));

                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .h(px(if mobile { 38.0 } else { 34.0 }))
                        .px(px(4.0))
                        .rounded(px(10.0))
                        .bg(pal.surface_alt)
                        .border_1()
                        .border_color(pal.border)
                        .child(up_btn)
                        .child(
                            text(display_path)
                                .flex_1()
                                .min_w(px(0.0))
                                .number_of_lines(1u32)
                                .text_overflow(nsh_core::EllipsizeMode::Head)
                                .text_size(px(12.5))
                                .text_color(pal.fg),
                        )
                        .child(refresh_btn)
                }))
                // Balanced single-row primary actions: Upload (+ Upload Folder on desktop) + New Folder
                .child(dynamic(move || {
                    let pal = Palette::for_dark(dark.get());
                    let tr = crate::i18n::Tr(lang.get());
                    let is_virtual_drives = t_actions.files.remote_path.get()
                        == relaydesk_core::file_transfer::WINDOWS_DRIVES_VIRTUAL_PATH;
                    let mkdir_open = t_actions.files.show_mkdir.get();
                    let btn_h = if mobile { 38.0 } else { 32.0 };

                    let t_ul_file = t_actions.clone();
                    let st_ul_file = st_actions.clone();
                    let t_ul_dir = t_actions.clone();
                    let st_ul_dir = st_actions.clone();
                    let t_mk_toggle = t_actions.clone();

                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            view()
                                .when(mobile, |v| v.flex_1())
                                .h(px(btn_h))
                                .px(px(12.0))
                                .rounded(px(9.0))
                                .bg(pal.primary)
                                .shadow_xs()
                                .flex_row()
                                .items_center()
                                .justify_center()
                                .gap(px(6.0))
                                .cursor(Cursor::Pointer)
                                .hover(|s| s.opacity(0.9))
                                .active(|s| s.opacity(0.75))
                                .role(AccessibilityRole::Button)
                                .on_press(move |_: &PressEvent| {
                                    let t = t_ul_file.clone();
                                    let st_u = st_ul_file.clone();
                                    app_owner.run(|| {
                                        spawn(async move {
                                            let tr = crate::i18n::Tr(st_u.language.get_untracked());
                                            if let Err(err) = validate_upload_dest(
                                                &t.files.remote_path.get_untracked(),
                                            ) {
                                                toast_upload_dest_error(&st_u, &t, err);
                                                return;
                                            }
                                            if t.closing.load(std::sync::atomic::Ordering::Acquire)
                                                || !t.connected.get_untracked()
                                                || t.disconnected.get_untracked().is_some()
                                            {
                                                st_u.show_toast(tr.pick(
                                                    "连接已断开，无法上传文件",
                                                    "Disconnected; cannot upload files",
                                                ));
                                                return;
                                            }
                                            let pol = t.files.conflict_policy.get_untracked();
                                            if is_mobile() {
                                                let picked = pick_files(
                                                    nsh_core::picker::FilePickRequest::default(),
                                                )
                                                .await;
                                                if tab_is_closed(&t) || picked.is_empty() {
                                                    return;
                                                }
                                                if let Err(err) = validate_upload_dest(
                                                    &t.files.remote_path.get_untracked(),
                                                ) {
                                                    toast_upload_dest_error(&st_u, &t, err);
                                                    return;
                                                }
                                                let base_dir = picked_upload_base_dir();
                                                for f in picked {
                                                    let tr = crate::i18n::Tr(
                                                        st_u.language.get_untracked(),
                                                    );
                                                    match validate_picked_file_status(&f) {
                                                        Ok(()) => {}
                                                        Err(PickedUploadError::TooLarge {
                                                            name,
                                                            len,
                                                        }) => {
                                                            st_u.show_toast(if tr.is_zh() {
                                                                format!(
                                                                    "文件过大，无法读取：{name} ({})",
                                                                    format_file_size(len)
                                                                )
                                                            } else {
                                                                format!(
                                                                    "File too large to read: {name} ({})",
                                                                    format_file_size(len)
                                                                )
                                                            });
                                                            continue;
                                                        }
                                                        Err(PickedUploadError::WriteFailed(
                                                            err,
                                                        )) => {
                                                            st_u.show_toast(err);
                                                            continue;
                                                        }
                                                    }
                                                    let raw_name = f.name.clone();
                                                    let data = f.data.clone();
                                                    let base = base_dir.clone();
                                                    let write_res = tokio::task::spawn_blocking(
                                                        move || {
                                                            write_picked_file_sync(
                                                                &base,
                                                                &raw_name,
                                                                data.bytes(),
                                                            )
                                                        },
                                                    )
                                                    .await;
                                                    match write_res {
                                                        Ok(Ok((safe_name, path))) => {
                                                            if tab_is_closed(&t)
                                                                || !t.connected.get_untracked()
                                                                || t.disconnected
                                                                    .get_untracked()
                                                                    .is_some()
                                                            {
                                                                crate::state::remove_temp_upload_async(
                                                                    path,
                                                                );
                                                                continue;
                                                            }
                                                            let cur_dest = match validate_upload_dest(
                                                                &t.files.remote_path.get_untracked(),
                                                            ) {
                                                                Ok(d) => d,
                                                                Err(err) => {
                                                                    crate::state::remove_temp_upload_async(path);
                                                                    toast_upload_dest_error(
                                                                        &st_u, &t, err,
                                                                    );
                                                                    continue;
                                                                }
                                                            };
                                                            let enqueued = t.handle.upload_path(
                                                                path.clone(),
                                                                cur_dest,
                                                                pol,
                                                            );
                                                            t.register_temp_upload_if_enqueued(
                                                                enqueued,
                                                                safe_name.clone(),
                                                                path,
                                                            );
                                                            if !enqueued {
                                                                st_u.show_toast(if tr.is_zh() {
                                                                    format!(
                                                                        "上传队列已满或连接已断开：{safe_name}"
                                                                    )
                                                                } else {
                                                                    format!(
                                                                        "Upload queue full or disconnected: {safe_name}"
                                                                    )
                                                                });
                                                            }
                                                        }
                                                        Ok(Err(e)) => {
                                                            st_u.show_toast(if tr.is_zh() {
                                                                format!("暂存上传文件失败：{e}")
                                                            } else {
                                                                format!(
                                                                    "Failed to stage upload: {e}"
                                                                )
                                                            });
                                                        }
                                                        Err(e) => {
                                                            st_u.show_toast(if tr.is_zh() {
                                                                format!("暂存上传任务异常：{e}")
                                                            } else {
                                                                format!(
                                                                    "Upload staging task failed: {e}"
                                                                )
                                                            });
                                                        }
                                                    }
                                                }
                                            } else if let Ok(paths) =
                                                file_dialog().open_files().await
                                            {
                                                if tab_is_closed(&t) {
                                                    return;
                                                }
                                                let dest = match validate_upload_dest(
                                                    &t.files.remote_path.get_untracked(),
                                                ) {
                                                    Ok(d) => d,
                                                    Err(err) => {
                                                        toast_upload_dest_error(&st_u, &t, err);
                                                        return;
                                                    }
                                                };
                                                if !t.connected.get_untracked()
                                                    || t.disconnected.get_untracked().is_some()
                                                {
                                                    return;
                                                }
                                                for p in paths {
                                                    t.handle.upload_path(p, dest.clone(), pol);
                                                }
                                            }
                                        });
                                    });
                                })
                                .child(icon_view(Icon::Upload, 15.0, pal.primary_fg))
                                .child(
                                    text(tr.upload_files())
                                        .text_size(px(13.0))
                                        .font_weight(WEIGHT_REGULAR)
                                        .text_color(pal.primary_fg),
                                ),
                        )
                        .children((!mobile).then(|| {
                            view()
                                .h(px(btn_h))
                                .px(px(11.0))
                                .rounded(px(9.0))
                                .bg(pal.surface_alt)
                                .border_1()
                                .border_color(pal.border)
                                .flex_row()
                                .items_center()
                                .justify_center()
                                .gap(px(5.0))
                                .cursor(Cursor::Pointer)
                                .hover(move |s| s.bg(pal.hover_surface))
                                .active(|s| s.opacity(0.75))
                                .role(AccessibilityRole::Button)
                                .on_press(move |_: &PressEvent| {
                                    let t = t_ul_dir.clone();
                                    let st_u = st_ul_dir.clone();
                                    app_owner.run(|| {
                                        spawn(async move {
                                            if let Err(err) = validate_upload_dest(
                                                &t.files.remote_path.get_untracked(),
                                            ) {
                                                toast_upload_dest_error(&st_u, &t, err);
                                                return;
                                            }
                                            let pol = t.files.conflict_policy.get_untracked();
                                            if let Ok(Some(dir)) =
                                                file_dialog().open_folder().await
                                            {
                                                if tab_is_closed(&t) {
                                                    return;
                                                }
                                                let dest = match validate_upload_dest(
                                                    &t.files.remote_path.get_untracked(),
                                                ) {
                                                    Ok(d) => d,
                                                    Err(err) => {
                                                        toast_upload_dest_error(&st_u, &t, err);
                                                        return;
                                                    }
                                                };
                                                if !t.connected.get_untracked()
                                                    || t.disconnected.get_untracked().is_some()
                                                {
                                                    return;
                                                }
                                                t.handle.upload_path(dir, dest, pol);
                                            }
                                        });
                                    });
                                })
                                .child(icon_view(Icon::Folder, 14.0, pal.muted))
                                .child(
                                    text(tr.upload_folder())
                                        .text_size(px(12.5))
                                        .font_weight(WEIGHT_REGULAR)
                                        .text_color(pal.fg),
                                )
                        }))
                        .children((!is_virtual_drives).then(|| {
                            view()
                                .when(mobile, |v| v.flex_1())
                                .h(px(btn_h))
                                .px(px(12.0))
                                .rounded(px(9.0))
                                .bg(if mkdir_open {
                                    pal.badge_bg
                                } else {
                                    pal.surface_alt
                                })
                                .border_1()
                                .border_color(if mkdir_open {
                                    pal.primary
                                } else {
                                    pal.border
                                })
                                .flex_row()
                                .items_center()
                                .justify_center()
                                .gap(px(6.0))
                                .cursor(Cursor::Pointer)
                                .hover(move |s| s.bg(pal.hover_surface))
                                .active(|s| s.opacity(0.75))
                                .role(AccessibilityRole::Button)
                                .on_press(move |_: &PressEvent| {
                                    let opening = !t_mk_toggle.files.show_mkdir.get_untracked();
                                    t_mk_toggle.files.show_mkdir.set(opening);
                                    if opening {
                                        t_mk_toggle.files.action_menu_entry.set(None);
                                        t_mk_toggle.files.renaming_path.set(None);
                                        t_mk_toggle.files.rename_text.set(String::new());
                                    } else {
                                        t_mk_toggle.files.mkdir_text.set(String::new());
                                    }
                                })
                                .child(icon_view(
                                    Icon::FolderPlus,
                                    15.0,
                                    if mkdir_open { pal.primary } else { pal.muted },
                                ))
                                .child(
                                    text(tr.create_folder())
                                        .text_size(px(13.0))
                                        .font_weight(WEIGHT_REGULAR)
                                        .text_color(if mkdir_open {
                                            pal.primary
                                        } else {
                                            pal.fg
                                        }),
                                )
                        }))
                }))
                // Collapsible inline New Folder bar (keeps browsing clean until needed)
                .child(when(
                    move || {
                        t_mkdir_cond.files.show_mkdir.get()
                            && t_mkdir_cond.files.remote_path.get()
                                != relaydesk_core::file_transfer::WINDOWS_DRIVES_VIRTUAL_PATH
                    },
                    move || {
                        let s_mk1 = st_mkdir.clone();
                        let s_mk2 = st_mkdir2.clone();
                        let t_mk1 = t_mkdir.clone();
                        let t_mk2 = t_mkdir2.clone();
                        let t_cancel = t_mkdir_cancel.clone();
                        let t_esc = t_mkdir_esc.clone();
                        let mk_sig = tab.files.mkdir_text;
                        view()
                            .p(px(8.0))
                            .rounded(px(10.0))
                            .bg(move || Palette::for_dark(dark.get()).badge_bg)
                            .border_1()
                            .border_color(move || Palette::for_dark(dark.get()).primary)
                            .gap(px(6.0))
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .child(icon_view(
                                        Icon::FolderPlus,
                                        13.0,
                                        move || Palette::for_dark(dark.get()).primary,
                                    ))
                                    .child(
                                        text(move || {
                                            crate::i18n::Tr(lang.get())
                                                .pick("新建文件夹", "New Folder")
                                        })
                                        .text_size(px(11.5))
                                        .font_weight(WEIGHT_HEADING)
                                        .text_color(move || {
                                            Palette::for_dark(dark.get()).primary
                                        }),
                                    ),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .gap_1()
                                    .child(
                                        styled_input(
                                            mk_sig,
                                            move || {
                                                crate::i18n::Tr(lang.get())
                                                    .new_folder_placeholder()
                                                    .to_string()
                                            },
                                            false,
                                            dark,
                                        )
                                        .auto_focus(true)
                                        .flex_1()
                                        .on_key_press(move |k: &str| {
                                            if k == "Escape" {
                                                t_esc.files.show_mkdir.set(false);
                                                t_esc.files.mkdir_text.set(String::new());
                                            }
                                        })
                                        .on_submit(move |_: &str| do_mkdir(&s_mk1, &t_mk1)),
                                    )
                                    .child(action_btn(
                                        move || crate::i18n::Tr(lang.get()).pick("确定", "OK"),
                                        move || Palette::for_dark(dark.get()).primary,
                                        rgb(0xffffff),
                                        None,
                                        move || do_mkdir(&s_mk2, &t_mk2),
                                    ))
                                    .child(action_btn(
                                        move || crate::i18n::Tr(lang.get()).cancel(),
                                        move || Palette::for_dark(dark.get()).surface,
                                        move || Palette::for_dark(dark.get()).fg,
                                        None,
                                        move || {
                                            t_cancel.files.show_mkdir.set(false);
                                            t_cancel.files.mkdir_text.set(String::new());
                                        },
                                    )),
                            )
                    },
                ))
                // Cross-platform inline rename bar (works identically on Linux GTK, Windows, and
                // Android — avoids `alert_dialog().input()` which Linux GTK does not render!).
                .child(when(
                    move || t_rn_cond.files.renaming_path.get().is_some(),
                    move || {
                        let s_sub = st_rn_bar.clone();
                        let s_ok = st_rn_bar.clone();
                        let t_sub = t_rn_bar.clone();
                        let t_ok = t_rn_bar.clone();
                        let t_cancel = t_rn_bar.clone();
                        let t_esc = t_rn_bar.clone();
                        let rn_sig = t_rn_bar.files.rename_text;
                        view()
                            .p(px(8.0))
                            .rounded(px(10.0))
                            .bg(move || Palette::for_dark(dark.get()).badge_bg)
                            .border_1()
                            .border_color(move || Palette::for_dark(dark.get()).primary)
                            .gap(px(6.0))
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(5.0))
                                    .child(icon_view(
                                        Icon::Edit,
                                        13.0,
                                        move || Palette::for_dark(dark.get()).primary,
                                    ))
                                    .child(
                                        text(move || crate::i18n::Tr(lang.get()).rename())
                                            .text_size(px(11.5))
                                            .font_weight(WEIGHT_HEADING)
                                            .text_color(move || {
                                                Palette::for_dark(dark.get()).primary
                                            }),
                                    ),
                            )
                            .child(
                                view()
                                    .flex_row()
                                    .gap_1()
                                    .child(
                                        styled_input(
                                            rn_sig,
                                            move || {
                                                crate::i18n::Tr(lang.get()).rename().to_string()
                                            },
                                            false,
                                            dark,
                                        )
                                        .auto_focus(true)
                                        .select_text_on_focus(true)
                                        .flex_1()
                                        .on_key_press(move |k: &str| {
                                            if k == "Escape" {
                                                t_esc.files.renaming_path.set(None);
                                                t_esc.files.rename_text.set(String::new());
                                            }
                                        })
                                        .on_submit(move |_: &str| do_rename(&s_sub, &t_sub)),
                                    )
                                    .child(action_btn(
                                        move || crate::i18n::Tr(lang.get()).pick("确定", "OK"),
                                        move || Palette::for_dark(dark.get()).primary,
                                        rgb(0xffffff),
                                        None,
                                        move || do_rename(&s_ok, &t_ok),
                                    ))
                                    .child(action_btn(
                                        move || crate::i18n::Tr(lang.get()).cancel(),
                                        move || Palette::for_dark(dark.get()).surface,
                                        move || Palette::for_dark(dark.get()).fg,
                                        None,
                                        move || {
                                            t_cancel.files.renaming_path.set(None);
                                            t_cancel.files.rename_text.set(String::new());
                                        },
                                    )),
                            )
                    },
                )),
        )
        // Clean single-row remote file list with trailing `⋮` overflow action menu
        .child(
            scroll().flex_1().child(dynamic(move || {
                let is_dark = dark.get();
                let pal = Palette::for_dark(is_dark);
                let tr = crate::i18n::Tr(lang.get());
                let cur_path_for_entries = t_entries.files.remote_path.get();
                let entries = t_entries.files.remote_entries.get();
                let loading = t_entries.files.files_loading.get();
                let err = t_entries.files.files_error.get();
                let has_entries = !entries.is_empty();
                let has_err = err.is_some();

                view()
                    .px(px(10.0))
                    .py(px(8.0))
                    .when(mobile, |v| v.pb_safe_area_plus(px(16.0)))
                    .gap(px(2.0))
                    .children(err.map(|e| {
                        view()
                            .p(px(10.0))
                            .mb(px(6.0))
                            .rounded(px(10.0))
                            .bg(pal.danger_bg)
                            .child(text(e).text_size(px(12.0)).text_color(pal.danger))
                    }))
                    .children((loading && !has_entries).then(|| {
                        view()
                            .py(px(40.0))
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .child(icon_view(Icon::Refresh, 22.0, pal.muted))
                            .child(
                                text(tr.loading())
                                    .text_size(px(13.0))
                                    .text_color(pal.muted),
                            )
                    }))
                    .children((!loading && !has_entries && !has_err).then(|| {
                        view()
                            .py(px(48.0))
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .child(
                                view()
                                    .size(px(48.0))
                                    .rounded(px(14.0))
                                    .bg(pal.surface_alt)
                                    .items_center()
                                    .justify_center()
                                    .child(icon_view(Icon::Folder, 24.0, pal.muted)),
                            )
                            .child(
                                text(tr.empty_folder())
                                    .text_size(px(13.0))
                                    .text_color(pal.muted),
                            )
                    }))
                    .children(entries.into_iter().map(|entry| {
                        let t_open = t_entries.clone();
                        let t_more = t_entries.clone();
                        let t_ctx = t_entries.clone();
                        let is_drive_entry = cur_path_for_entries
                            == relaydesk_core::file_transfer::WINDOWS_DRIVES_VIRTUAL_PATH
                            || relaydesk_core::file_transfer::is_windows_drive_root_or_virtual(
                                &entry.path,
                            );
                        let is_dir = entry.is_dir;
                        let (icon, icon_bg, icon_fg) =
                            entry_icon_style(is_drive_entry, is_dir, &entry.name, is_dark, pal);
                        let subtitle = format_entry_subtitle(&entry, is_drive_entry, tr);

                        let ep = entry.path.clone();
                        let ename = entry.name.clone();
                        let more_test_id = format!("file-more-{}", entry.name);
                        let entry_for_tap = entry.clone();
                        let entry_for_more = entry.clone();
                        let entry_for_ctx = entry;

                        let tile_sz = if mobile { 38.0 } else { 32.0 };
                        let icon_sz = if mobile { 18.0 } else { 15.0 };

                        let main_area = view()
                            .flex_1()
                            .min_w(px(0.0))
                            .min_h(px(if mobile { 48.0 } else { 38.0 }))
                            .px(px(6.0))
                            .py(px(6.0))
                            .rounded(px(9.0))
                            .flex_row()
                            .items_center()
                            .gap(px(10.0))
                            .cursor(Cursor::Pointer)
                            .active(|s| s.opacity(0.72))
                            .role(AccessibilityRole::Button)
                            .on_press(move |_: &PressEvent| {
                                if is_dir {
                                    t_open.files.action_menu_entry.set(None);
                                    t_open.files.files_loading.set(true);
                                    t_open.handle.list_files(ep.clone());
                                } else if !is_drive_entry {
                                    t_open.files.action_menu_entry.set(Some(entry_for_tap.clone()));
                                }
                            })
                            .child(
                                view()
                                    .size(px(tile_sz))
                                    .rounded(px(10.0))
                                    .bg(icon_bg)
                                    .flex_shrink(0.0)
                                    .items_center()
                                    .justify_center()
                                    .child(icon_view(icon, icon_sz, icon_fg)),
                            )
                            .child(
                                view()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .gap(px(2.0))
                                    .child(
                                        text(ename)
                                            .truncate()
                                            .text_size(px(if mobile { 14.0 } else { 13.0 }))
                                            .font_weight(WEIGHT_REGULAR)
                                            .text_color(pal.fg),
                                    )
                                    .child(
                                        text(subtitle)
                                            .truncate()
                                            .text_size(px(if mobile { 11.5 } else { 11.0 }))
                                            .text_color(pal.muted),
                                    ),
                            );

                        let trailing = if is_drive_entry {
                            view()
                                .size(px(32.0))
                                .flex_shrink(0.0)
                                .items_center()
                                .justify_center()
                                .child(icon_view(Icon::ChevronRight, 16.0, pal.muted))
                        } else {
                            let more_btn = view()
                                .test_id(&more_test_id)
                                .size(px(if mobile { 38.0 } else { 30.0 }))
                                .rounded(px(8.0))
                                .flex_shrink(0.0)
                                .items_center()
                                .justify_center()
                                .cursor(Cursor::Pointer)
                                .hover(move |s| s.bg(pal.surface_alt))
                                .active(|s| s.opacity(0.62))
                                .role(AccessibilityRole::Button)
                                .label(tr.file_more_actions())
                                .on_press(move |_: &PressEvent| {
                                    t_more
                                        .files
                                        .action_menu_entry
                                        .set(Some(entry_for_more.clone()));
                                })
                                .child(icon_view(
                                    Icon::MoreVertical,
                                    if mobile { 18.0 } else { 15.0 },
                                    pal.muted,
                                ));
                            if !mobile {
                                more_btn.tooltip(tip(tr.file_more_actions()))
                            } else {
                                more_btn
                            }
                        };

                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .px(px(4.0))
                            .py(px(2.0))
                            .rounded(px(10.0))
                            .border_b_1()
                            .border_color(if is_dark {
                                rgba(0xffffff0a)
                            } else {
                                rgba(0x0f172a0d)
                            })
                            .hover(move |s| s.bg(pal.hover_surface))
                            .when(!mobile && !is_drive_entry, |v| {
                                v.on_context_menu(move |_: &ContextMenuEvent| {
                                    t_ctx
                                        .files
                                        .action_menu_entry
                                        .set(Some(entry_for_ctx.clone()));
                                })
                            })
                            .child(main_area)
                            .child(trailing)
                    }))
            })),
        )
        // Transfers queue footer (isolated so progress updates never disturb file list or inputs)
        .child(dynamic(move || {
            let pal = Palette::for_dark(dark.get());
            let tr = crate::i18n::Tr(lang.get());
            let transfers = t_xfers.files.transfers.get();
            let has_finished = transfers.iter().any(|xf| xf.finished.is_some());
            let t_clear = t_xfers.clone();
            (!transfers.is_empty()).then(|| {
                view()
                    .max_h(px(176.0))
                    .px(px(12.0))
                    .pt(px(10.0))
                    .when(mobile, |v| v.pb_safe_area_plus(px(10.0)))
                    .when(!mobile, |v| v.pb(px(10.0)))
                    .border_t_1()
                    .border_color(pal.border)
                    .bg(pal.surface)
                    .gap(px(6.0))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        text(tr.transfers_title())
                                            .text_size(px(12.0))
                                            .font_weight(WEIGHT_HEADING)
                                            .text_color(pal.muted),
                                    )
                                    .child(badge(
                                        transfers.len().to_string(),
                                        pal.badge_bg,
                                        pal.primary,
                                    )),
                            )
                            .children(has_finished.then(|| {
                                view()
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded(px(6.0))
                                    .cursor(Cursor::Pointer)
                                    .hover(move |s| s.bg(pal.hover_surface))
                                    .active(|s| s.opacity(0.7))
                                    .role(AccessibilityRole::Button)
                                    .on_press(move |_: &PressEvent| {
                                        t_clear
                                            .files
                                            .transfers
                                            .update(|list| list.retain(|x| x.finished.is_none()));
                                    })
                                    .child(
                                        text(tr.clear_finished_transfers())
                                            .text_size(px(11.0))
                                            .text_color(pal.muted),
                                    )
                            })),
                    )
                    .child(
                        scroll().flex_1().child(
                            view().gap(px(6.0)).children(transfers.into_iter().map(|xf| {
                                let pct_frac = if xf.total_bytes > 0 {
                                    (xf.done_bytes as f32 / xf.total_bytes as f32).clamp(0.0, 1.0)
                                } else if xf.finished.is_some() {
                                    1.0
                                } else {
                                    0.0
                                };
                                let pct_val = (pct_frac * 100.0).round() as u32;
                                let status = match &xf.finished {
                                    Some((true, _)) => tr.transfer_done().to_string(),
                                    Some((false, err)) => format!("{}: {err}", tr.transfer_failed()),
                                    None => format!("{pct_val}%"),
                                };
                                let bar_color = match xf.finished {
                                    Some((true, _)) => pal.success,
                                    Some((false, _)) => pal.danger,
                                    None => pal.primary,
                                };
                                let is_active = xf.finished.is_none();
                                let xf_id = xf.id;
                                let t_cancel_xf = t_xfers.clone();
                                view()
                                    .p(px(8.0))
                                    .rounded(px(8.0))
                                    .bg(pal.surface_alt)
                                    .border_1()
                                    .border_color(pal.border)
                                    .gap(px(5.0))
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap_2()
                                            .child(
                                                view()
                                                    .flex_1()
                                                    .min_w(px(0.0))
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(6.0))
                                                    .child(icon_view(
                                                        if xf.is_upload {
                                                            Icon::Upload
                                                        } else {
                                                            Icon::Download
                                                        },
                                                        12.5,
                                                        bar_color,
                                                    ))
                                                    .child(
                                                        text(xf.name)
                                                            .flex_1()
                                                            .min_w(px(0.0))
                                                            .truncate()
                                                            .text_size(px(12.0))
                                                            .text_color(pal.fg),
                                                    ),
                                            )
                                            .child(
                                                view()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(4.0))
                                                    .flex_shrink(0.0)
                                                    .child(
                                                        text(status)
                                                            .text_size(px(11.0))
                                                            .text_color(bar_color),
                                                    )
                                                    .children(is_active.then(|| {
                                                        icon_btn(
                                                            Icon::Close,
                                                            11.0,
                                                            pal.muted,
                                                            pal.danger_bg,
                                                            Some(tr.cancel()),
                                                            move || {
                                                                t_cancel_xf
                                                                    .handle
                                                                    .cancel_transfer(xf_id)
                                                            },
                                                        )
                                                        .size(px(20.0))
                                                    })),
                                            ),
                                    )
                                    .child(
                                        view()
                                            .w_full()
                                            .h(px(4.0))
                                            .rounded(px(999.0))
                                            .bg(pal.border)
                                            .overflow_hidden()
                                            .child(
                                                view()
                                                    .h_full()
                                                    .w(DefiniteLength::Fraction(Percentage(
                                                        pct_frac,
                                                    )))
                                                    .rounded(px(999.0))
                                                    .bg(bar_color),
                                            ),
                                    )
                            })),
                        ),
                    )
            })
        }))
        // `⋮` Entry Action Sheet (Download / Rename / Delete) mounted cleanly inside the drawer
        .child(when(
            move || t_menu_cond.files.action_menu_entry.get().is_some(),
            move || {
                if !mobile {
                    let t_esc = t_menu.clone();
                    nsh_core::element::on_key("escape", move |_| {
                        t_esc.files.action_menu_entry.set(None);
                    });
                }
                let s_m = st_menu.clone();
                let t_m = t_menu.clone();
                dynamic(move || {
                    let is_dark = dark.get();
                    let pal = Palette::for_dark(is_dark);
                    let tr = crate::i18n::Tr(lang.get());
                    let Some(entry) = t_m.files.action_menu_entry.get() else {
                        return view().into_element();
                    };

                    let t_bg = t_m.clone();
                    let t_x = t_m.clone();
                    let t_dl = t_m.clone();
                    let st_dl = s_m.clone();
                    let t_rn = t_m.clone();
                    let t_del = t_m.clone();

                    let (icon, icon_bg, icon_fg) =
                        entry_icon_style(false, entry.is_dir, &entry.name, is_dark, pal);
                    let subtitle = format_entry_subtitle(&entry, false, tr);
                    let ep_dl = entry.path.clone();
                    let ename_dl = entry.name.clone();
                    let ep_rn = entry.path.clone();
                    let ename_rn = entry.name.clone();
                    let ep_del = entry.path.clone();
                    let ename_del = entry.name.clone();
                    let row_h = if mobile { 48.0 } else { 40.0 };

                    let menu_item = |ic: Icon,
                                     ic_bg: Rgba,
                                     ic_fg: Rgba,
                                     label_txt: &'static str,
                                     text_col: Rgba,
                                     hover_bg: Rgba,
                                     on_tap: Box<dyn Fn()>| {
                        view()
                            .w_full()
                            .h(px(row_h))
                            .px(px(10.0))
                            .rounded(px(10.0))
                            .flex_row()
                            .items_center()
                            .gap(px(12.0))
                            .cursor(Cursor::Pointer)
                            .hover(move |s| s.bg(hover_bg))
                            .active(|s| s.opacity(0.72))
                            .role(AccessibilityRole::Button)
                            .on_press(move |_: &PressEvent| on_tap())
                            .child(
                                view()
                                    .size(px(30.0))
                                    .rounded(px(8.0))
                                    .bg(ic_bg)
                                    .items_center()
                                    .justify_center()
                                    .child(icon_view(ic, 16.0, ic_fg)),
                            )
                            .child(
                                text(label_txt)
                                    .text_size(px(if mobile { 14.5 } else { 13.5 }))
                                    .font_weight(WEIGHT_REGULAR)
                                    .text_color(text_col),
                            )
                    };

                    let sheet_card = view()
                        .w_full()
                        .rounded(px(if mobile { 16.0 } else { 12.0 }))
                        .bg(pal.surface)
                        .border_1()
                        .border_color(pal.border)
                        .shadow_2xl()
                        .p(px(12.0))
                        .gap(px(6.0))
                        .children(mobile.then(|| {
                            view().w_full().items_center().pb(px(2.0)).child(
                                view()
                                    .w(px(36.0))
                                    .h(px(4.0))
                                    .rounded(px(999.0))
                                    .bg(pal.border),
                            )
                        }))
                        // Item preview header
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .px(px(4.0))
                                .py(px(4.0))
                                .child(
                                    view()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .flex_row()
                                        .items_center()
                                        .gap(px(10.0))
                                        .child(
                                            view()
                                                .size(px(36.0))
                                                .rounded(px(10.0))
                                                .bg(icon_bg)
                                                .flex_shrink(0.0)
                                                .items_center()
                                                .justify_center()
                                                .child(icon_view(icon, 18.0, icon_fg)),
                                        )
                                        .child(
                                            view()
                                                .flex_1()
                                                .min_w(px(0.0))
                                                .gap(px(2.0))
                                                .child(
                                                    text(entry.name)
                                                        .truncate()
                                                        .text_size(px(14.0))
                                                        .font_weight(WEIGHT_HEADING)
                                                        .text_color(pal.fg),
                                                )
                                                .child(
                                                    text(subtitle)
                                                        .truncate()
                                                        .text_size(px(11.5))
                                                        .text_color(pal.muted),
                                                ),
                                        ),
                                )
                                .child(icon_btn(
                                    Icon::Close,
                                    15.0,
                                    pal.muted,
                                    pal.hover_surface,
                                    Some(tr.close()),
                                    move || t_x.files.action_menu_entry.set(None),
                                )),
                        )
                        .child(view().w_full().h(px(1.0)).bg(pal.border))
                        // 1. Download
                        .child(menu_item(
                            Icon::Download,
                            pal.badge_bg,
                            pal.primary,
                            tr.download(),
                            pal.fg,
                            pal.hover_surface,
                            Box::new(move || {
                                t_dl.files.action_menu_entry.set(None);
                                let dst = t_dl.files.local_download_dir.get_untracked();
                                let pol = t_dl.files.conflict_policy.get_untracked();
                                t_dl.handle.download_path(ep_dl.clone(), dst, pol);
                                let tr_now = crate::i18n::Tr(st_dl.language.get_untracked());
                                st_dl.show_toast(if tr_now.is_zh() {
                                    format!("开始下载：{ename_dl}")
                                } else {
                                    format!("Downloading: {ename_dl}")
                                });
                            }),
                        ))
                        // 2. Rename
                        .child(menu_item(
                            Icon::Edit,
                            pal.surface_alt,
                            pal.fg,
                            tr.rename(),
                            pal.fg,
                            pal.hover_surface,
                            Box::new(move || {
                                t_rn.files.action_menu_entry.set(None);
                                t_rn.files.show_mkdir.set(false);
                                t_rn.files.mkdir_text.set(String::new());
                                t_rn.files.renaming_path.set(Some(ep_rn.clone()));
                                t_rn.files.rename_text.set(ename_rn.clone());
                            }),
                        ))
                        .child(view().w_full().h(px(1.0)).bg(pal.border))
                        // 3. Delete
                        .child(menu_item(
                            Icon::Trash,
                            pal.danger_bg,
                            pal.danger,
                            tr.delete(),
                            pal.danger,
                            pal.danger_bg,
                            Box::new(move || {
                                t_del.files.action_menu_entry.set(None);
                                let t = t_del.clone();
                                let target_path = ep_del.clone();
                                let answer = alert_dialog()
                                    .title(tr.confirm_delete())
                                    .description(ename_del.clone())
                                    .cancel("cancel", tr.cancel())
                                    .destructive("delete", tr.delete())
                                    .show();
                                app_owner.run(|| {
                                    spawn(async move {
                                        if answer
                                            .await
                                            .is_ok_and(|r| r.action.as_deref() == Some("delete"))
                                        {
                                            if tab_is_closed(&t) {
                                                return;
                                            }
                                            // Host replies to `FileDeleteRequest` with a fresh
                                            // `FileListResponse` (including any error); do NOT
                                            // follow up with a redundant `list_files` that would
                                            // overwrite error feedback.
                                            t.files.files_loading.set(true);
                                            t.handle.delete_remote(target_path);
                                        }
                                    });
                                });
                            }),
                        ));

                    view()
                        .absolute()
                        .inset_0()
                        .child(
                            view()
                                .test_id("file-action-menu-backdrop")
                                .absolute()
                                .inset_0()
                                .bg(rgba(0x00000066))
                                .on_press(move |_: &PressEvent| {
                                    t_bg.files.action_menu_entry.set(None);
                                }),
                        )
                        .child(
                            view()
                                .absolute()
                                .inset_0()
                                .when(mobile, |v| {
                                    v.justify_end()
                                        .px(px(10.0))
                                        .pb_safe_area_plus(px(10.0))
                                })
                                .when(!mobile, |v| v.items_center().justify_center().p(px(16.0)))
                                .pointer_events(PointerEvents::BoxNone)
                                .child(sheet_card),
                        )
                        .into_element()
                })
            },
        ));

    if mobile {
        let t_backdrop = tab;
        view()
            .absolute()
            .inset_0()
            .flex_row()
            .justify_end()
            .child(
                view()
                    .test_id("files-drawer-backdrop")
                    .absolute()
                    .inset_0()
                    .bg(rgba(0x00000066))
                    .on_press(move |_: &PressEvent| close_files_drawer(&t_backdrop)),
            )
            .child(drawer_panel)
            .into_element()
    } else {
        drawer_panel.into_element()
    }
}

fn entry_icon_style(
    is_drive: bool,
    is_dir: bool,
    name: &str,
    dark: bool,
    pal: Palette,
) -> (Icon, Rgba, Rgba) {
    if is_drive {
        return (Icon::HardDrive, pal.badge_bg, pal.primary);
    }
    if is_dir {
        let bg = if dark {
            rgba(0xf59e0b22)
        } else {
            rgb(0xfef3c7)
        };
        let fg = if dark { rgb(0xfbbf24) } else { rgb(0xd97706) };
        return (Icon::Folder, bg, fg);
    }
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "svg" | "bmp" | "ico" | "heic" => (
            Icon::File,
            if dark {
                rgba(0x8b5cf624)
            } else {
                rgb(0xede9fe)
            },
            if dark { rgb(0xa78bfa) } else { rgb(0x7c3aed) },
        ),
        "zip" | "7z" | "rar" | "tar" | "gz" | "xz" | "bz2" | "zst" => (
            Icon::File,
            if dark {
                rgba(0xf9731624)
            } else {
                rgb(0xffedd5)
            },
            if dark { rgb(0xfb923c) } else { rgb(0xea580c) },
        ),
        "mp4" | "mkv" | "mov" | "webm" | "avi" | "mp3" | "wav" | "flac" | "ogg" | "m4a" => (
            Icon::File,
            if dark {
                rgba(0xec489924)
            } else {
                rgb(0xfce7f3)
            },
            if dark { rgb(0xf472b6) } else { rgb(0xdb2777) },
        ),
        "exe" | "msi" | "apk" | "deb" | "rpm" | "dmg" | "appimage" => (
            Icon::File,
            if dark {
                rgba(0x10b98124)
            } else {
                rgb(0xd1fae5)
            },
            if dark { rgb(0x34d399) } else { rgb(0x059669) },
        ),
        "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "json" | "toml" | "yaml" | "yml" | "md"
        | "txt" | "log" | "sh" | "ps1" | "bat" | "xml" | "html" | "css" | "c" | "cpp" | "h"
        | "go" | "java" | "kt" | "ini" | "cfg" | "pdf" | "doc" | "docx" | "xls" | "xlsx"
        | "ppt" | "pptx" => (Icon::File, pal.badge_bg, pal.primary),
        _ => (Icon::File, pal.surface_alt, pal.muted),
    }
}

fn format_entry_subtitle(entry: &FileEntry, is_drive: bool, tr: crate::i18n::Tr) -> String {
    if is_drive {
        return tr.file_kind_drive().to_string();
    }
    let primary = if entry.is_dir {
        tr.file_kind_folder().to_string()
    } else {
        format_file_size(entry.size)
    };
    match format_unix_date(entry.modified_unix) {
        Some(date) => format!("{primary} · {date}"),
        None => primary,
    }
}

/// Convert Unix epoch seconds (`> 0`) into a compact `YYYY-MM-DD` date string (UTC).
fn format_unix_date(ts: u64) -> Option<String> {
    if ts == 0 {
        return None;
    }
    let days = (ts / 86_400) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    Some(format!("{y:04}-{m:02}-{d:02}"))
}

/// Validate a single remote file/folder name segment for mkdir and rename operations.
fn validate_remote_entry_name(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty");
    }
    if trimmed == "." || trimmed == ".." || trimmed.contains(['/', '\\', '\0']) {
        return Err("invalid");
    }
    Ok(trimmed.to_string())
}

fn do_mkdir(st: &AppState, tab: &SessionTab) {
    let raw = tab.files.mkdir_text.get_untracked();
    if raw.trim().is_empty() {
        return;
    }
    let tr = crate::i18n::Tr(st.language.get_untracked());
    let name = match validate_remote_entry_name(&raw) {
        Ok(n) => n,
        Err(_) => {
            st.show_toast(tr.pick(
                "文件夹名称无效（不能包含 / \\ 或为 . / ..）",
                "Invalid folder name (cannot contain / \\ or be . / ..)",
            ));
            return;
        }
    };
    let cur = tab.files.remote_path.get_untracked();
    let Some(full) = build_mkdir_target_path(&cur, &name) else {
        return;
    };
    tab.files.files_loading.set(true);
    tab.handle.mkdir(full);
    tab.files.mkdir_text.set(String::new());
    tab.files.show_mkdir.set(false);
}

pub(super) fn handle_file_drop(st: &AppState, tab: &SessionTab, uris: &[String], from_canvas: bool) {
    let dest = match validate_upload_dest(&tab.files.remote_path.get_untracked()) {
        Ok(d) => d,
        Err(err) => {
            if matches!(err, UploadDestError::Empty) && from_canvas {
                tab.files.show_files.set(true);
            }
            toast_upload_dest_error(st, tab, err);
            return;
        }
    };
    let tr = crate::i18n::Tr(st.language.get_untracked());
    let conflict = tab.files.conflict_policy.get_untracked();
    let mut uploaded = 0usize;
    for uri in uris {
        if let Some(path) = file_uri_to_path(uri)
            && tab.handle.upload_path(path, dest.clone(), conflict) {
                uploaded += 1;
            }
    }
    if uploaded > 0 {
        if from_canvas {
            tab.files.show_files.set(true);
        }
        tab.notice.set(Some(if tr.is_zh() {
            format!("开始上传 {uploaded} 个拖拽文件/目录...")
        } else {
            format!("Uploading {uploaded} dropped item(s)...")
        }));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UploadDestError {
    VirtualDrives,
    Empty,
}

fn validate_upload_dest(dest: &str) -> Result<String, UploadDestError> {
    let trimmed = dest.trim();
    if trimmed.is_empty() {
        return Err(UploadDestError::Empty);
    }
    if trimmed == relaydesk_core::file_transfer::WINDOWS_DRIVES_VIRTUAL_PATH {
        return Err(UploadDestError::VirtualDrives);
    }
    Ok(dest.to_string())
}

fn toast_upload_dest_error(st: &AppState, tab: &SessionTab, err: UploadDestError) {
    let tr = crate::i18n::Tr(st.language.get_untracked());
    match err {
        UploadDestError::VirtualDrives => {
            st.show_toast(tr.pick(
                "不能直接上传到驱动器列表，请先进入某个磁盘目录",
                "Cannot upload to Drives list; open a drive folder first",
            ));
        }
        UploadDestError::Empty => {
            tab.files.files_loading.set(true);
            tab.handle.list_files(String::new());
            st.show_toast(tr.pick(
                "请先在远端文件面板选择目标目录后再上传",
                "Please choose a remote folder in Files before uploading",
            ));
        }
    }
}

fn build_mkdir_target_path(cur: &str, name: &str) -> Option<String> {
    let trimmed = cur.trim();
    if trimmed.is_empty()
        || trimmed == relaydesk_core::file_transfer::WINDOWS_DRIVES_VIRTUAL_PATH
    {
        return None;
    }
    let full = join_remote_child(trimmed, name);
    if relaydesk_core::file_transfer::is_windows_drive_root_or_virtual(&full) {
        return None;
    }
    Some(full)
}

fn do_rename(st: &AppState, tab: &SessionTab) {
    let Some(old_path) = tab.files.renaming_path.get_untracked() else {
        return;
    };
    let raw = tab.files.rename_text.get_untracked();
    let tr = crate::i18n::Tr(st.language.get_untracked());
    let new_name = match validate_remote_entry_name(&raw) {
        Ok(n) => n,
        Err(_) => {
            st.show_toast(tr.pick(
                "名称无效（不能为空、不能包含 / \\ 或为 . / ..）",
                "Invalid name (cannot be empty, contain / \\, or be . / ..)",
            ));
            return;
        }
    };
    tab.files.renaming_path.set(None);
    tab.files.rename_text.set(String::new());
    if relaydesk_core::file_transfer::is_windows_drive_root_or_virtual(&old_path) {
        return;
    }
    let new_path = join_remote_sibling(&old_path, &new_name);
    if new_path != old_path {
        tab.files.files_loading.set(true);
        tab.handle.rename_remote(old_path, new_path);
    }
}

fn format_file_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn join_remote_child(base: &str, child: &str) -> String {
    let sep = if base.contains('\\') { '\\' } else { '/' };
    if base.is_empty() || base == "/" {
        format!("/{child}")
    } else if base.ends_with('/') || base.ends_with('\\') {
        format!("{base}{child}")
    } else {
        format!("{base}{sep}{child}")
    }
}

fn join_remote_sibling(old_path: &str, new_name: &str) -> String {
    if let Some((parent, _)) = old_path.rsplit_once(['/', '\\']) {
        let sep = if old_path.contains('\\') { '\\' } else { '/' };
        if parent.is_empty() {
            format!("/{new_name}")
        } else {
            format!("{parent}{sep}{new_name}")
        }
    } else {
        new_name.to_string()
    }
}

fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    if let Ok(parsed) = url::Url::parse(uri)
        && parsed.scheme() == "file" {
            return parsed.to_file_path().ok();
        }
    let p = PathBuf::from(uri);
    p.exists().then_some(p)
}

static UPLOAD_STAGE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Debug, PartialEq, Eq)]
enum PickedUploadError {
    TooLarge { name: String, len: u64 },
    WriteFailed(String),
}

fn validate_picked_file_status(f: &nsh_core::picker::PickedFile) -> Result<(), PickedUploadError> {
    match f.status {
        nsh_core::picker::PickedStatus::Read => Ok(()),
        nsh_core::picker::PickedStatus::TooLarge => Err(PickedUploadError::TooLarge {
            name: f.name.clone(),
            len: f.len,
        }),
        _ => Err(PickedUploadError::WriteFailed(format!(
            "unreadable picked file: {}",
            f.name
        ))),
    }
}

fn picked_upload_base_dir() -> PathBuf {
    crate::state::picked_upload_base_dir()
}

fn sanitize_upload_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == '\0' {
                '_'
            } else {
                c
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "upload.bin".to_string()
    } else {
        cleaned
    }
}

fn write_picked_file_sync(
    base_dir: &std::path::Path,
    raw_name: &str,
    bytes: &[u8],
) -> std::io::Result<(String, PathBuf)> {
    let seq = UPLOAD_STAGE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let subdir = base_dir.join(format!("{}-{nanos}-{seq}", std::process::id()));
    std::fs::create_dir_all(&subdir)?;
    let safe_name = sanitize_upload_filename(raw_name);
    let path = subdir.join(&safe_name);
    if let Err(err) = std::fs::write(&path, bytes) {
        let _ = std::fs::remove_dir_all(&subdir);
        return Err(err);
    }
    Ok((safe_name, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picked_file_status_rejects_too_large_and_stages_then_cleans_up() {
        let too_large = nsh_core::picker::PickedFile::too_large(
            "huge.iso",
            "application/octet-stream",
            4 * 1024 * 1024 * 1024,
        );
        assert_eq!(
            validate_picked_file_status(&too_large),
            Err(PickedUploadError::TooLarge {
                name: "huge.iso".to_string(),
                len: 4 * 1024 * 1024 * 1024,
            })
        );

        let ok_file = nsh_core::picker::PickedFile::new(
            "report.txt",
            "text/plain",
            nsh_core::image::ImageData::new(b"hello".to_vec()),
        );
        assert_eq!(validate_picked_file_status(&ok_file), Ok(()));

        let base = std::env::temp_dir()
            .join(format!("relaydesk-ui-stage-test-{}", std::process::id()))
            .join("relaydesk-upload");
        let _ = std::fs::remove_dir_all(base.parent().unwrap());

        let (name1, path1) = write_picked_file_sync(&base, "dir/dup.txt", b"first").unwrap();
        let (name2, path2) = write_picked_file_sync(&base, "dir/dup.txt", b"second").unwrap();
        assert_eq!(name1, "dir_dup.txt");
        assert_eq!(name2, "dir_dup.txt");
        assert_ne!(path1, path2, "concurrent same-name uploads must not collide");
        assert_eq!(std::fs::read(&path1).unwrap(), b"first");
        assert_eq!(std::fs::read(&path2).unwrap(), b"second");

        let sub1 = path1.parent().unwrap().to_path_buf();
        crate::state::remove_temp_upload(&path1);
        assert!(!path1.exists());
        assert!(!sub1.exists());
        assert!(path2.exists(), "cleaning upload 1 must not touch upload 2");

        crate::state::remove_temp_upload(&path2);
        assert!(!path2.exists());
        let _ = std::fs::remove_dir_all(base.parent().unwrap());
    }

    #[test]
    fn validate_remote_entry_name_rejects_traversal_and_separators() {
        assert_eq!(validate_remote_entry_name("  report.pdf  "), Ok("report.pdf".into()));
        for bad in ["", "   ", ".", "..", "a/b", r"a\b", "a\0b"] {
            assert!(
                validate_remote_entry_name(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn build_mkdir_target_path_allows_drive_root_parent_and_rejects_virtual() {
        assert_eq!(build_mkdir_target_path("", "NewFolder"), None);
        assert_eq!(build_mkdir_target_path("__drives__", "NewFolder"), None);
        assert_eq!(
            build_mkdir_target_path(r"C:\", "NewFolder"),
            Some(r"C:\NewFolder".to_string())
        );
        assert_eq!(
            build_mkdir_target_path("D:/", "Projects"),
            Some("D:/Projects".to_string())
        );
        assert_eq!(
            build_mkdir_target_path("/tmp", "sub"),
            Some("/tmp/sub".to_string())
        );
    }

    #[test]
    fn validate_upload_dest_rejects_empty_and_virtual_drives() {
        assert_eq!(validate_upload_dest(""), Err(UploadDestError::Empty));
        assert_eq!(validate_upload_dest("   "), Err(UploadDestError::Empty));
        assert_eq!(
            validate_upload_dest(relaydesk_core::file_transfer::WINDOWS_DRIVES_VIRTUAL_PATH),
            Err(UploadDestError::VirtualDrives)
        );
        assert_eq!(
            validate_upload_dest(r"C:\Users\demo"),
            Ok(r"C:\Users\demo".to_string())
        );
        assert_eq!(validate_upload_dest("/tmp"), Ok("/tmp".to_string()));
    }

    #[test]
    fn format_unix_date_handles_epoch_leap_year_and_current_dates() {
        assert_eq!(format_unix_date(0), None);
        assert_eq!(format_unix_date(1), Some("1970-01-01".to_string()));
        assert_eq!(format_unix_date(951_782_400), Some("2000-02-29".to_string()));
        assert_eq!(format_unix_date(1_798_502_400), Some("2026-12-29".to_string()));
    }

    #[test]
    fn headless_mobile_files_drawer_three_dot_menu_and_back_unwinding() {
        use nsh_core::element::Os;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;

        let _guard = crate::tests::test_config_lock();
        let dir = crate::tests::reset_isolated_test_config_dir("files-drawer-three-dot");

        #[component]
        fn ThreeDotHarness() -> impl IntoElement {
            let st = AppState::init();
            st.connect_lan("127.0.0.1".into(), 1, "123456".into(), None);
            let tab = st.sessions.get_untracked()[0].clone();
            tab.files.show_files.set(true);
            tab.files.remote_path.set(r"C:\Users\demo".to_string());
            tab.files.remote_parent.set(Some(r"C:\Users".to_string()));
            tab.files.remote_entries.set(vec![
                FileEntry {
                    name: "Projects".to_string(),
                    path: r"C:\Users\demo\Projects".to_string(),
                    is_dir: true,
                    size: 0,
                    modified_unix: 1_798_502_400,
                },
                FileEntry {
                    name: "notes.txt".to_string(),
                    path: r"C:\Users\demo\notes.txt".to_string(),
                    is_dir: false,
                    size: 2048,
                    modified_unix: 1_798_502_400,
                },
            ]);
            crate::root_shell(st)
        }

        let mut cfg = EngineConfig::new(nsh_testing::windowed_root::<ThreeDotHarness>());
        cfg.environment.os = Os::Android;
        let mut app = Headless::start(cfg).expect("headless starts");
        app.wait_for("Projects").expect("folder entry visible");
        app.wait_for("notes.txt").expect("file entry visible");

        // Inline clutter buttons must stay hidden behind the trailing `⋮` overflow menu.
        assert!(
            !app.screen().texts().contains(&"下载"),
            "Download button should live inside the `⋮` action menu, not inline on every row"
        );
        assert!(
            !app.screen().texts().contains(&"删除"),
            "Delete button should live inside the `⋮` action menu, not inline on every row"
        );

        // Open `⋮` menu on folder -> shows Download, Rename, Delete without entering folder.
        app.press("id:file-more-Projects")
            .expect("opens `⋮` action menu for folder");
        app.wait_for("下载").expect("menu shows Download");
        app.wait_for("重命名").expect("menu shows Rename");
        app.wait_for("删除").expect("menu shows Delete");

        // Android Back dismisses action menu without closing the files drawer.
        app.back().expect("Back closes action menu");
        assert!(
            !app.screen().texts().contains(&"下载"),
            "action menu should close on Back"
        );
        app.wait_for("Projects")
            .expect("files drawer remains open after dismissing action menu");

        // Open `⋮` menu on file and choose Rename -> opens inline rename bar.
        app.press("id:file-more-notes.txt")
            .expect("opens `⋮` action menu for file");
        app.wait_for("重命名").expect("menu shows Rename");
        app.press("重命名").expect("triggers inline rename bar");
        app.wait_for("确定").expect("inline rename bar visible");
        app.back().expect("Back closes rename bar");
        assert!(
            !app.screen().texts().contains(&"确定"),
            "inline rename bar should close on Back"
        );

        // Tap New (`新建`) -> opens collapsible New Folder bar -> Back closes it cleanly.
        app.press("新建").expect("toggles inline New Folder bar");
        app.wait_for("新建文件夹")
            .expect("inline New Folder bar visible");
        app.back().expect("Back closes New Folder bar");
        assert!(
            !app.screen().texts().contains(&"新建文件夹"),
            "inline New Folder bar should close on Back"
        );
        app.wait_for("Projects")
            .expect("files drawer stays open after dismissing New Folder bar");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closing_session_while_async_dialog_pending_does_not_panic() {
        use nsh_core::element::Os;
        use nsh_engine::EngineConfig;
        use nsh_testing::Headless;
        use std::sync::{Arc, Mutex};

        let _guard = crate::tests::test_config_lock();
        let dir = crate::tests::reset_isolated_test_config_dir("files-drawer-close-await");

        static GUARD_HIT: Mutex<Option<bool>> = Mutex::new(None);
        *GUARD_HIT.lock().unwrap() = None;

        #[component]
        fn CloseAwaitHarness() -> impl IntoElement {
            let st = AppState::init();
            st.connect_lan("127.0.0.1".into(), 1, "1234".into(), None);
            let tab = st.sessions.get_untracked()[0].clone();
            let tid = tab.id;
            let done_sig = signal(false);
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            let tx_slot = Arc::new(Mutex::new(Some(tx)));

            // Simulate an `app_owner` async file picker / delete confirmation dialog whose
            // `.await` finishes AFTER `close_session` has disposed `tab.owner`.
            let t_async = tab.clone();
            let st_done = st.clone();
            st.app_owner.run(|| {
                spawn(async move {
                    let _ = rx.await;
                    let closed = tab_is_closed(&t_async);
                    *GUARD_HIT.lock().unwrap() = Some(closed);
                    if !closed {
                        // Would panic on disposed `tab.owner` if `tab_is_closed` missed disposal!
                        let _ = t_async.files.remote_path.get_untracked();
                    }
                    st_done.shutdown_all();
                    done_sig.set(true);
                });
            });

            // Close session (disposes `tab.owner` on next frame), then resolve dialog after disposal.
            st.close_session(tid);
            let tx_after = Arc::clone(&tx_slot);
            st.app_owner.run(|| {
                spawn(async move {
                    next_frame().await;
                    next_frame().await;
                    if let Some(tx) = tx_after.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                });
            });

            view().child(dynamic(move || {
                if done_sig.get() {
                    text("files-close-await-ok")
                } else {
                    text("waiting")
                }
            }))
        }

        let mut cfg = EngineConfig::new(nsh_testing::windowed_root::<CloseAwaitHarness>());
        cfg.environment.os = Os::Linux;
        let mut app = Headless::start(cfg).expect("headless starts");
        app.wait_for("files-close-await-ok").unwrap();
        assert_eq!(
            *GUARD_HIT.lock().unwrap(),
            Some(true),
            "post-await callback must observe tab_is_closed == true without panicking"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
