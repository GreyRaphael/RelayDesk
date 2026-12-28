use crate::icons::{Icon, icon_view};
use crate::mobile_controls::close_files_drawer;
use crate::state::{AppState, SessionTab};
use crate::theme::{Palette, WEIGHT_HEADING, action_btn, icon_btn, is_mobile, styled_input};
use nsh_base::alert_dialog;
use nsh_core::prelude::*;
use relaydesk_proto::FileConflictPolicy;
use std::path::PathBuf;

fn tab_is_closed(tab: &SessionTab) -> bool {
    tab.closing.load(std::sync::atomic::Ordering::Acquire) || !tab.owner.is_live()
}

pub(super) fn files_drawer(st: AppState, tab: SessionTab, mobile: bool) -> impl IntoElement {
    let app_owner = st.app_owner;
    let dark = st.dark_mode;
    let lang = st.language;

    let st_drop = st.clone();
    let t_drop = tab.clone();
    let t_hdr = tab.clone();
    let t_path = tab.clone();
    let t_ul_file = tab.clone();
    let st_ul_file = st.clone();
    let t_ul_dir = tab.clone();
    let st_ul_dir = st.clone();
    let st_mkdir = st.clone();
    let st_mkdir2 = st.clone();
    let t_mkdir = tab.clone();
    let t_mkdir2 = tab.clone();
    let t_mkdir_cond = tab.clone();
    let t_rn_cond = tab.clone();
    let st_rn_bar = st.clone();
    let t_rn_bar = tab.clone();
    let t_entries = tab.clone();
    let t_xfers = tab.clone();

    view()
        .w(if mobile {
            DefiniteLength::Fraction(Percentage(0.88))
        } else {
            px(380.0).into()
        })
        .h_full()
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
            let t_conflict = t_hdr.clone();
            let t_close = t_hdr.clone();
            let conflict_label = match conflict {
                FileConflictPolicy::Rename => tr.pick("冲突:重命名", "Conflict:Rename"),
                FileConflictPolicy::Overwrite => tr.pick("冲突:覆盖", "Conflict:Overwrite"),
                FileConflictPolicy::Skip => tr.pick("冲突:跳过", "Conflict:Skip"),
            };
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .px(px(12.0))
                .when(mobile, |v| v.pt_safe_area_plus(px(10.0)).pb(px(10.0)))
                .when(!mobile, |v| v.py(px(10.0)))
                .border_b_1()
                .border_color(pal.border)
                .child(
                    text(tr.remote_files_title())
                        .text_size(px(14.0))
                        .font_weight(WEIGHT_HEADING)
                        .text_color(pal.fg),
                )
                .child(
                    view()
                        .flex_row()
                        .gap_1()
                        .child(action_btn(
                            conflict_label,
                            pal.surface_alt,
                            pal.muted,
                            Some(pal.border),
                            move || {
                                let next = match t_conflict.files.conflict_policy.get_untracked() {
                                    FileConflictPolicy::Rename => FileConflictPolicy::Overwrite,
                                    FileConflictPolicy::Overwrite => FileConflictPolicy::Skip,
                                    FileConflictPolicy::Skip => FileConflictPolicy::Rename,
                                };
                                t_conflict.files.conflict_policy.set(next);
                            },
                        ))
                        .child(icon_btn(
                            Icon::Close,
                            15.0,
                            pal.fg,
                            pal.hover_surface,
                            Some(tr.close()),
                            move || close_files_drawer(&t_close),
                        )),
                )
        }))
        // Path & upload controls (mkdir input statically mounted so progress ticks never drop focus!)
        .child(
            view()
                .p(px(10.0))
                .gap_2()
                .border_b_1()
                .border_color(move || Palette::for_dark(dark.get()).border)
                .child(dynamic(move || {
                    let pal = Palette::for_dark(dark.get());
                    let tr = crate::i18n::Tr(lang.get());
                    let cur_path = t_path.files.remote_path.get();
                    let parent = t_path.files.remote_parent.get();
                    let t_up = t_path.clone();
                    let t_ref = t_path.clone();
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .children(parent.map(|p| {
                            action_btn("↑", pal.surface_alt, pal.fg, Some(pal.border), move || {
                                t_up.files.files_loading.set(true);
                                t_up.handle.list_files(p.clone());
                            })
                        }))
                        .child(
                            text(if cur_path.is_empty() {
                                "/".to_string()
                            } else if cur_path == relaydesk_core::file_transfer::WINDOWS_DRIVES_VIRTUAL_PATH {
                                tr.pick("驱动器列表", "Drives").to_string()
                            } else {
                                cur_path
                            })
                            .flex_1()
                            .text_size(px(12.0))
                            .text_color(pal.muted),
                        )
                        .child(action_btn(
                            tr.refresh(),
                            pal.surface_alt,
                            pal.fg,
                            Some(pal.border),
                            move || {
                                t_ref.files.files_loading.set(true);
                                t_ref.handle.list_files(t_ref.files.remote_path.get_untracked());
                            },
                        ))
                }))
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap_1()
                        .child(action_btn(
                            move || crate::i18n::Tr(lang.get()).upload_files(),
                            move || Palette::for_dark(dark.get()).primary,
                            rgb(0xffffff),
                            None,
                            move || {
                                let t = t_ul_file.clone();
                                let st_u = st_ul_file.clone();
                                app_owner.run(|| {
                                    spawn(async move {
                                        let tr = crate::i18n::Tr(st_u.language.get_untracked());
                                        if let Err(err) =
                                            validate_upload_dest(&t.files.remote_path.get_untracked())
                                        {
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
                                            if let Err(err) =
                                                validate_upload_dest(&t.files.remote_path.get_untracked())
                                            {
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
                                                    Err(PickedUploadError::WriteFailed(err)) => {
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
                                                            || t.disconnected.get_untracked().is_some()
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
                                                                toast_upload_dest_error(&st_u, &t, err);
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
                                                            format!("Failed to stage upload: {e}")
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
                                        } else if let Ok(paths) = file_dialog().open_files().await {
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
                            },
                        ))
                        .children((!mobile).then(|| {
                            action_btn(
                                move || crate::i18n::Tr(lang.get()).upload_folder(),
                                move || Palette::for_dark(dark.get()).surface_alt,
                                move || Palette::for_dark(dark.get()).fg,
                                None,
                                move || {
                                    let t = t_ul_dir.clone();
                                    let st_u = st_ul_dir.clone();
                                    app_owner.run(|| {
                                        spawn(async move {
                                            if let Err(err) =
                                                validate_upload_dest(&t.files.remote_path.get_untracked())
                                            {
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
                                },
                            )
                        })),
                )
                .child(when(
                    move || {
                        t_mkdir_cond.files.remote_path.get()
                            != relaydesk_core::file_transfer::WINDOWS_DRIVES_VIRTUAL_PATH
                    },
                    move || {
                        let s_mk1 = st_mkdir.clone();
                        let s_mk2 = st_mkdir2.clone();
                        let t_mk1 = t_mkdir.clone();
                        let t_mk2 = t_mkdir2.clone();
                        let mk_sig = tab.files.mkdir_text;
                        let mk_esc = tab.files.mkdir_text;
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
                                .flex_1()
                                .on_key_press(move |k: &str| {
                                    if k == "Escape" {
                                        mk_esc.set(String::new());
                                    }
                                })
                                .on_submit(move |_: &str| do_mkdir(&s_mk1, &t_mk1)),
                            )
                            .child(action_btn(
                                move || crate::i18n::Tr(lang.get()).create_folder(),
                                move || Palette::for_dark(dark.get()).surface_alt,
                                move || Palette::for_dark(dark.get()).fg,
                                None,
                                move || do_mkdir(&s_mk2, &t_mk2),
                            ))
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
                            .rounded(px(8.0))
                            .bg(move || Palette::for_dark(dark.get()).badge_bg)
                            .border_1()
                            .border_color(move || Palette::for_dark(dark.get()).primary)
                            .gap_1()
                            .child(
                                text(move || crate::i18n::Tr(lang.get()).rename())
                                    .text_size(px(11.5))
                                    .font_weight(WEIGHT_HEADING)
                                    .text_color(move || Palette::for_dark(dark.get()).primary),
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
                                        move || Palette::for_dark(dark.get()).surface_alt,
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
        // Remote file list (uses native OS alert dialogs for Rename & Delete confirmation!)
        .child(
            scroll().flex_1().child(dynamic(move || {
                let pal = Palette::for_dark(dark.get());
                let tr = crate::i18n::Tr(lang.get());
                let cur_path_for_entries = t_entries.files.remote_path.get();
                let entries = t_entries.files.remote_entries.get();
                let loading = t_entries.files.files_loading.get();
                let err = t_entries.files.files_error.get();

                view()
                    .p(px(8.0))
                    .when(mobile, |v| v.pb_safe_area_plus(px(12.0)))
                    .gap_1()
                    .children(err.map(|e| text(e).text_size(px(12.0)).text_color(pal.danger)))
                    .children(loading.then(|| {
                        text(tr.loading())
                            .text_size(px(12.5))
                            .text_color(pal.muted)
                    }))
                    .children((!loading && entries.is_empty()).then(|| {
                        text(tr.empty_folder())
                            .text_size(px(12.5))
                            .text_color(pal.muted)
                    }))
                    .children(entries.into_iter().map(|entry| {
                        let t_open = t_entries.clone();
                        let t_dl = t_entries.clone();
                        let t_rn = t_entries.clone();
                        let t_del = t_entries.clone();
                        let is_drive_entry = cur_path_for_entries
                            == relaydesk_core::file_transfer::WINDOWS_DRIVES_VIRTUAL_PATH
                            || relaydesk_core::file_transfer::is_windows_drive_root_or_virtual(
                                &entry.path,
                            );

                        let ep = entry.path.clone();
                        let ep_dl = entry.path.clone();
                        let ep_rn = entry.path.clone();
                        let ep_del = entry.path.clone();
                        let ename = entry.name.clone();
                        let ename_rn = entry.name.clone();
                        let ename_del = entry.name.clone();
                        let is_dir = entry.is_dir;
                        let size_label = (!is_dir).then(|| format_file_size(entry.size));

                        let name_row = view()
                            .when(!mobile, |v| {
                                v.flex_1().min_w(px(0.0)).min_h(px(32.0)).py(px(4.0))
                            })
                            .when(mobile, |v| {
                                v.w_full()
                                    .min_h(px(44.0))
                                    .py(px(8.0))
                                    .px(px(4.0))
                                    .rounded(px(6.0))
                            })
                            .overflow_hidden()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .when(is_dir, |v| {
                                v.cursor(Cursor::Pointer)
                                    .role(AccessibilityRole::Button)
                                    .active(|s| s.opacity(0.72))
                            })
                            .on_press(move |_: &PressEvent| {
                                if is_dir {
                                    t_open.files.files_loading.set(true);
                                    t_open.handle.list_files(ep.clone());
                                }
                            })
                            .child(icon_view(
                                if is_dir { Icon::Folder } else { Icon::File },
                                if mobile { 18.0 } else { 15.0 },
                                if is_dir {
                                    rgb(0xf59e0b)
                                } else {
                                    pal.muted
                                },
                            ))
                            .child(
                                text(ename)
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .text_size(px(if mobile { 14.0 } else { 12.5 }))
                                    .text_color(pal.fg),
                            )
                            .children(size_label.map(|sz| {
                                text(sz)
                                    .text_size(px(if mobile { 12.0 } else { 11.0 }))
                                    .text_color(pal.muted)
                            }));

                        let actions_row = view()
                            .flex_row()
                            .flex_shrink(0.0)
                            .when(mobile, |v| {
                                v.w_full()
                                    .pt(px(8.0))
                                    .border_t_1()
                                    .border_color(pal.border)
                                    .gap_2()
                            })
                            .when(!mobile, |v| v.gap_1())
                            .child(action_btn(
                                tr.download(),
                                pal.surface,
                                pal.fg,
                                Some(pal.border),
                                move || {
                                    let dst = t_dl.files.local_download_dir.get_untracked();
                                    let pol = t_dl.files.conflict_policy.get_untracked();
                                    t_dl.handle.download_path(ep_dl.clone(), dst, pol);
                                },
                            ))
                            .child(action_btn(
                                tr.rename(),
                                pal.surface,
                                pal.muted,
                                Some(pal.border),
                                move || {
                                    t_rn.files.renaming_path.set(Some(ep_rn.clone()));
                                    t_rn.files.rename_text.set(ename_rn.clone());
                                },
                            ))
                            .child(action_btn(
                                tr.delete(),
                                pal.danger_bg,
                                pal.danger,
                                None,
                                move || {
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
                                            if answer.await.is_ok_and(|r| {
                                                r.action.as_deref() == Some("delete")
                                            }) {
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
                                },
                            ));

                        view()
                            .p(px(8.0))
                            .rounded(px(8.0))
                            .bg(pal.surface_alt)
                            .hover(move |s| s.bg(pal.hover_surface))
                            .when(mobile, |v| v.gap(px(6.0)))
                            .when(!mobile, |v| {
                                v.flex_row().items_center().justify_between().gap_2()
                            })
                            .child(name_row)
                            .children((!is_drive_entry).then_some(actions_row))
                    }))
            })),
        )
        // Transfers queue footer (isolated so progress updates never disturb file list or inputs)
        .child(dynamic(move || {
            let pal = Palette::for_dark(dark.get());
            let tr = crate::i18n::Tr(lang.get());
            let transfers = t_xfers.files.transfers.get();
            (!transfers.is_empty()).then(|| {
                view()
                    .max_h(px(150.0))
                    .p(px(10.0))
                    .when(mobile, |v| v.pb_safe_area_plus(px(10.0)))
                    .border_t_1()
                    .border_color(pal.border)
                    .gap_1()
                    .child(
                        text(tr.transfers_title())
                            .text_size(px(11.5))
                            .font_weight(WEIGHT_HEADING)
                            .text_color(pal.muted),
                    )
                    .child(
                        scroll().flex_1().child(
                            view().gap_1().children(transfers.into_iter().map(|xf| {
                                let pct_val = if xf.total_bytes > 0 {
                                    ((xf.done_bytes as f64 / xf.total_bytes as f64) * 100.0)
                                        .clamp(0.0, 100.0) as u32
                                } else {
                                    100
                                };
                                let status = match &xf.finished {
                                    Some((true, _)) => tr.transfer_done().to_string(),
                                    Some((false, err)) => format!("{}: {err}", tr.transfer_failed()),
                                    None => format!("{pct_val}%"),
                                };
                                let arrow = if xf.is_upload { "↑" } else { "↓" };
                                let is_active = xf.finished.is_none();
                                let xf_id = xf.id;
                                let t_cancel_xf = t_xfers.clone();
                                view()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        text(format!("{arrow} {}", xf.name))
                                            .flex_1()
                                            .text_size(px(11.5))
                                            .text_color(pal.fg),
                                    )
                                    .child(
                                        text(status)
                                            .text_size(px(11.0))
                                            .text_color(match xf.finished {
                                                Some((true, _)) => pal.success,
                                                Some((false, _)) => pal.danger,
                                                None => pal.primary,
                                            }),
                                    )
                                    .children(is_active.then(|| {
                                        icon_btn(
                                            Icon::Close,
                                            11.0,
                                            pal.muted,
                                            pal.danger_bg,
                                            Some(tr.cancel()),
                                            move || t_cancel_xf.handle.cancel_transfer(xf_id),
                                        )
                                        .size(px(20.0))
                                    }))
                            })),
                        ),
                    )
            })
        }))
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
