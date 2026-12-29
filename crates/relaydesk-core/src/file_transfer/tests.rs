use super::fs_ops::*;
use super::*;
use std::collections::VecDeque;

#[test]
fn chunked_transfer_and_clipboard_batch_roundtrip() {
    let root = std::env::temp_dir().join(format!("relaydesk-ft-test-{}", uuid::Uuid::new_v4()));
    let src_dir = root.join("src");
    let dst_dir = root.join("dst");
    fs::create_dir_all(&src_dir).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();

    // Create a 200 KiB file (> 3 chunks of 64 KiB) to verify stop-and-wait ACK pacing.
    let src_file = src_dir.join("payload.bin");
    let payload: Vec<u8> = (0..(200 * 1024)).map(|i| (i % 251) as u8).collect();
    fs::write(&src_file, &payload).unwrap();

    let mut sender = FileTransferEngine::new();
    let mut receiver = FileTransferEngine::new();

    let (msgs, _) = sender.start_outgoing_with_options(
        1,
        &src_file,
        None,
        dst_dir.to_string_lossy().to_string(),
        FileTransferPurpose::DirectSave,
        FileConflictPolicy::Rename,
        true,
    );
    let mut to_recv: VecDeque<ControlMsg> = msgs.into();
    let mut to_send: VecDeque<ControlMsg> = VecDeque::new();
    let mut saved: Option<PathBuf> = None;

    for _ in 0..64 {
        while let Some(m) = to_recv.pop_front() {
            let (replies, evs) = receiver.handle_message(m);
            for ev in evs {
                if let TransferEvent::Completed { saved_path, .. } = ev {
                    saved = saved_path;
                }
            }
            to_send.extend(replies);
        }
        while let Some(m) = to_send.pop_front() {
            let (replies, _) = sender.handle_message(m);
            to_recv.extend(replies);
        }
        if to_recv.is_empty() && to_send.is_empty() {
            break;
        }
    }

    let saved_path = saved.expect("receiver should complete upload");
    assert_eq!(fs::read(&saved_path).unwrap(), payload);

    // Verify ClipboardStage 2-file batch fires ClipboardFilesReady once both arrive.
    let f1 = src_dir.join("a.txt");
    let f2 = src_dir.join("b.txt");
    fs::write(&f1, b"alpha").unwrap();
    fs::write(&f2, b"beta").unwrap();
    let batch_id = 4242;
    let (m1, _) = sender.start_outgoing_with_options(
        10,
        &f1,
        None,
        String::new(),
        FileTransferPurpose::ClipboardStage {
            batch_id,
            batch_total: 2,
        },
        FileConflictPolicy::Rename,
        true,
    );
    let (m2, _) = sender.start_outgoing_with_options(
        11,
        &f2,
        None,
        String::new(),
        FileTransferPurpose::ClipboardStage {
            batch_id,
            batch_total: 2,
        },
        FileConflictPolicy::Rename,
        true,
    );
    to_recv.extend(m1);
    to_recv.extend(m2);
    let mut staged_ready: Option<Vec<PathBuf>> = None;
    for _ in 0..32 {
        while let Some(m) = to_recv.pop_front() {
            let (replies, evs) = receiver.handle_message(m);
            for ev in evs {
                if let TransferEvent::ClipboardFilesReady(paths) = ev {
                    staged_ready = Some(paths);
                }
            }
            to_send.extend(replies);
        }
        while let Some(m) = to_send.pop_front() {
            let (replies, _) = sender.handle_message(m);
            to_recv.extend(replies);
        }
        if to_recv.is_empty() && to_send.is_empty() {
            break;
        }
    }
    let staged = staged_ready.expect("ClipboardFilesReady should fire after 2 files");
    assert_eq!(staged.len(), 2);
    assert_eq!(fs::read(&staged[0]).unwrap(), b"alpha");
    assert_eq!(fs::read(&staged[1]).unwrap(), b"beta");

    // Verify path traversal sanitization & directory listing.
    assert_eq!(sanitize_filename("../../evil.exe"), "evil.exe");
    assert_eq!(sanitize_filename(r"C:\secret\doc.pdf"), "doc.pdf");
    let list = list_directory(&src_dir.to_string_lossy());
    match list {
        ControlMsg::FileListResponse { entries, error, .. } => {
            assert!(error.is_none());
            assert_eq!(entries.len(), 3);
        }
        other => panic!("unexpected: {other:?}"),
    }

    let stage_dir = staged[0].parent().map(Path::to_path_buf);
    for p in staged {
        let _ = fs::remove_file(p);
    }
    if let Some(dir) = stage_dir {
        let _ = fs::remove_dir(dir);
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn recursive_folder_conflict_policies_and_rename() {
    assert_eq!(
        sanitize_relative_path("../../proj/src/../main.rs"),
        PathBuf::from("proj/src/main.rs")
    );
    assert_eq!(
        sanitize_relative_path(r"C:\work\dir\a.txt"),
        PathBuf::from("work/dir/a.txt")
    );

    let root = std::env::temp_dir().join(format!("relaydesk-ft-dir-{}", uuid::Uuid::new_v4()));
    let src_tree = root.join("myproj");
    let dst_dir = root.join("dst");
    fs::create_dir_all(src_tree.join("nested")).unwrap();
    fs::create_dir_all(&dst_dir).unwrap();
    fs::write(src_tree.join("readme.txt"), b"v1").unwrap();
    fs::write(src_tree.join("nested/data.bin"), b"0123456789").unwrap();

    let mut sender = FileTransferEngine::new();
    let mut receiver = FileTransferEngine::new();
    let mut next_id = 1u64;
    let mut alloc = || {
        let id = next_id;
        next_id += 1;
        id
    };

    // 1. Recursive folder upload preserves nested tree.
    let (msgs, _) = sender.enqueue_outgoing_path(
        &mut alloc,
        &src_tree,
        dst_dir.to_string_lossy().to_string(),
        FileTransferPurpose::DirectSave,
        FileConflictPolicy::Overwrite,
        true,
    );
    let mut to_recv: VecDeque<ControlMsg> = msgs.into();
    let mut to_send: VecDeque<ControlMsg> = VecDeque::new();
    for _ in 0..32 {
        while let Some(m) = to_recv.pop_front() {
            let (replies, _) = receiver.handle_message(m);
            to_send.extend(replies);
        }
        while let Some(m) = to_send.pop_front() {
            let (replies, _) = sender.handle_message(m);
            to_recv.extend(replies);
        }
        if to_recv.is_empty() && to_send.is_empty() {
            break;
        }
    }
    assert_eq!(fs::read(dst_dir.join("myproj/readme.txt")).unwrap(), b"v1");
    assert_eq!(
        fs::read(dst_dir.join("myproj/nested/data.bin")).unwrap(),
        b"0123456789"
    );

    // 2. Skip policy preserves existing content; Overwrite replaces it.
    fs::write(src_tree.join("readme.txt"), b"v2").unwrap();
    let (skip_msgs, _) = sender.start_outgoing_with_options(
        alloc(),
        &src_tree.join("readme.txt"),
        Some("myproj/readme.txt".into()),
        dst_dir.to_string_lossy().to_string(),
        FileTransferPurpose::DirectSave,
        FileConflictPolicy::Skip,
        true,
    );
    for m in skip_msgs {
        let _ = receiver.handle_message(m);
    }
    assert_eq!(fs::read(dst_dir.join("myproj/readme.txt")).unwrap(), b"v1");

    let (ow_msgs, _) = sender.start_outgoing_with_options(
        alloc(),
        &src_tree.join("readme.txt"),
        Some("myproj/readme.txt".into()),
        dst_dir.to_string_lossy().to_string(),
        FileTransferPurpose::DirectSave,
        FileConflictPolicy::Overwrite,
        true,
    );
    for m in ow_msgs {
        let _ = receiver.handle_message(m);
    }
    assert_eq!(fs::read(dst_dir.join("myproj/readme.txt")).unwrap(), b"v2");

    // 3. Remote rename works and returns refreshed listing.
    let old_p = dst_dir.join("myproj/readme.txt");
    let new_p = dst_dir.join("myproj/README.md");
    let (replies, _) = receiver.handle_message(ControlMsg::FileRenameRequest {
        old_path: old_p.to_string_lossy().to_string(),
        new_path: new_p.to_string_lossy().to_string(),
    });
    assert!(!old_p.exists() && new_p.exists());
    assert!(matches!(
        replies.first(),
        Some(ControlMsg::FileListResponse { error: None, .. })
    ));

    // 4. Remote delete removes regular files and read-only files/directories cleanly.
    let mut perms = fs::metadata(&new_p).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&new_p, perms).unwrap();
    let (del_replies, _) = receiver.handle_message(ControlMsg::FileDeleteRequest {
        path: new_p.to_string_lossy().to_string(),
    });
    assert!(!new_p.exists(), "read-only file should be deleted");
    assert!(matches!(
        del_replies.first(),
        Some(ControlMsg::FileListResponse { error: None, .. })
    ));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn rejects_windows_drive_roots_and_virtual_paths() {
    assert!(is_windows_drive_root_or_virtual("__drives__"));
    assert!(is_windows_drive_root_or_virtual("C:\\"));
    assert!(is_windows_drive_root_or_virtual("d:/"));
    assert!(is_windows_drive_root_or_virtual("E:"));
    assert!(!is_windows_drive_root_or_virtual(r"C:\Users\alice"));
    assert!(!is_windows_drive_root_or_virtual("/tmp"));

    let mut engine = FileTransferEngine::new();
    for bad in ["__drives__", "C:\\", "D:/", ""] {
        let (del_msgs, _) = engine.handle_message(ControlMsg::FileDeleteRequest {
            path: bad.into(),
        });
        assert!(
            matches!(del_msgs.first(), Some(ControlMsg::FileListResponse { error: Some(_), .. })),
            "delete must reject {bad:?}"
        );
        let (rn_msgs, _) = engine.handle_message(ControlMsg::FileRenameRequest {
            old_path: bad.into(),
            new_path: r"C:\renamed".into(),
        });
        assert!(
            matches!(rn_msgs.first(), Some(ControlMsg::FileListResponse { error: Some(_), .. })),
            "rename must reject {bad:?}"
        );
        let (dl_msgs, dl_evs) = engine.handle_message(ControlMsg::FileDownloadRequest {
            remote_path: bad.into(),
            transfer_id: 99,
            conflict: FileConflictPolicy::Rename,
        });
        assert!(matches!(
            dl_msgs.first(),
            Some(ControlMsg::FileTransferFinish { id: 99, ok: false, .. })
        ));
        assert!(matches!(dl_evs.first(), Some(TransferEvent::Failed { id: 99, .. })));
    }
    for bad_mk in ["__drives__", "__drives__/foo", r"__drives__\bar", "C:\\", ""] {
        let (mk_msgs, _) = engine.handle_message(ControlMsg::FileMkdirRequest {
            path: bad_mk.into(),
        });
        assert!(
            matches!(mk_msgs.first(), Some(ControlMsg::FileListResponse { error: Some(_), .. })),
            "mkdir must reject {bad_mk:?}"
        );
    }

    #[cfg(unix)]
    {
        // Rejecting destructive operations on `/` must preserve real root entries instead of clearing them.
        let (del_root, _) = engine.handle_message(ControlMsg::FileDeleteRequest {
            path: "/".into(),
        });
        match del_root.first() {
            Some(ControlMsg::FileListResponse {
                path,
                entries,
                error: Some(_),
                ..
            }) => {
                assert_eq!(path, "/");
                assert!(!entries.is_empty(), "root listing must be preserved on error");
            }
            other => panic!("expected FileListResponse with preserved entries, got {other:?}"),
        }
    }
}

#[cfg(unix)]
#[test]
fn delete_and_collect_never_follow_symlinks() {
    use std::os::unix::fs::symlink;

    let root =
        std::env::temp_dir().join(format!("relaydesk-ft-symlink-{}", uuid::Uuid::new_v4()));
    let ext_dir = root.join("external");
    let work_dir = root.join("work");
    fs::create_dir_all(&ext_dir).unwrap();
    fs::create_dir_all(&work_dir).unwrap();

    let ext_file = ext_dir.join("keep.txt");
    fs::write(&ext_file, b"secret").unwrap();
    let mut perms = fs::metadata(&ext_file).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&ext_file, perms).unwrap();

    // Symlink inside `work_dir` pointing to `ext_dir` + self-referencing symlink cycle.
    let link_to_ext = work_dir.join("ext_link");
    symlink(&ext_dir, &link_to_ext).unwrap();
    let cycle_link = work_dir.join("self_loop");
    symlink(&work_dir, &cycle_link).unwrap();

    // Recursive collect must skip symlinks instead of looping / exfiltrating external files.
    let mut files = Vec::new();
    let mut empty_dirs = Vec::new();
    collect_dir_recursive(&work_dir, "work", &mut files, &mut empty_dirs);
    assert!(files.is_empty(), "symlinks must not be collected: {files:?}");

    // Deleting `link_to_ext` removes only the symlink and preserves `ext_dir/keep.txt` + perms.
    remove_path_clearing_readonly(&link_to_ext).unwrap();
    assert!(!link_to_ext.exists());
    assert!(ext_file.exists());
    assert!(fs::metadata(&ext_file).unwrap().permissions().readonly());

    // Restore write permission so cleanup succeeds.
    clear_readonly_file(&ext_file);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn overwrite_preserves_original_file_on_cancel_error_and_drop() {
    let root = std::env::temp_dir().join(format!("relaydesk-ft-ow-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let dest_file = root.join("important.bin");
    fs::write(&dest_file, b"ORIGINAL-DATA").unwrap();

    let dest_dir = root.to_string_lossy().to_string();

    // 1. Cancel mid-transfer preserves original file and deletes `.part`.
    let mut recv = FileTransferEngine::new();
    let _ = recv.handle_message(ControlMsg::FileTransferStart {
        id: 1,
        name: "important.bin".into(),
        total_bytes: 100,
        dest_dir: dest_dir.clone(),
        purpose: FileTransferPurpose::DirectSave,
        conflict: FileConflictPolicy::Overwrite,
    });
    let _ = recv.handle_message(ControlMsg::FileTransferChunk {
        id: 1,
        offset: 0,
        data: b"partial".to_vec(),
    });
    assert_eq!(fs::read(&dest_file).unwrap(), b"ORIGINAL-DATA");
    let _ = recv.cancel_and_pump(1);
    assert_eq!(fs::read(&dest_file).unwrap(), b"ORIGINAL-DATA");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

    // 2. Out-of-order chunk error preserves original file and deletes `.part`.
    let _ = recv.handle_message(ControlMsg::FileTransferStart {
        id: 2,
        name: "important.bin".into(),
        total_bytes: 100,
        dest_dir: dest_dir.clone(),
        purpose: FileTransferPurpose::DirectSave,
        conflict: FileConflictPolicy::Overwrite,
    });
    let (replies, _) = recv.handle_message(ControlMsg::FileTransferChunk {
        id: 2,
        offset: 10,
        data: b"bad".to_vec(),
    });
    assert!(matches!(
        replies.first(),
        Some(ControlMsg::FileTransferFinish { id: 2, ok: false, .. })
    ));
    assert_eq!(fs::read(&dest_file).unwrap(), b"ORIGINAL-DATA");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

    // 3. Drop (disconnect mid-transfer) preserves original file and deletes `.part`.
    let _ = recv.handle_message(ControlMsg::FileTransferStart {
        id: 3,
        name: "important.bin".into(),
        total_bytes: 100,
        dest_dir: dest_dir.clone(),
        purpose: FileTransferPurpose::DirectSave,
        conflict: FileConflictPolicy::Overwrite,
    });
    let _ = recv.handle_message(ControlMsg::FileTransferChunk {
        id: 3,
        offset: 0,
        data: b"halfway".to_vec(),
    });
    drop(recv);
    assert_eq!(fs::read(&dest_file).unwrap(), b"ORIGINAL-DATA");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

    // 4. Successful completion atomically replaces original file.
    let mut recv2 = FileTransferEngine::new();
    let _ = recv2.handle_message(ControlMsg::FileTransferStart {
        id: 4,
        name: "important.bin".into(),
        total_bytes: 8,
        dest_dir,
        purpose: FileTransferPurpose::DirectSave,
        conflict: FileConflictPolicy::Overwrite,
    });
    let (replies, _) = recv2.handle_message(ControlMsg::FileTransferChunk {
        id: 4,
        offset: 0,
        data: b"NEW-DATA".to_vec(),
    });
    assert!(matches!(
        replies.first(),
        Some(ControlMsg::FileTransferFinish { id: 4, ok: true, .. })
    ));
    assert_eq!(fs::read(&dest_file).unwrap(), b"NEW-DATA");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn outgoing_cancel_and_truncation_pump_pending_queue() {
    let root = std::env::temp_dir().join(format!("relaydesk-ft-pump-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let f1 = root.join("f1.bin");
    let f2 = root.join("f2.bin");
    let f3 = root.join("f3.bin");
    let big = vec![7u8; FILE_CHUNK_SIZE * 2];
    fs::write(&f1, &big).unwrap();
    fs::write(&f2, &big).unwrap();
    fs::write(&f3, b"third-file").unwrap();

    let mut sender = FileTransferEngine::new();
    let mut next_id = 1u64;
    let mut alloc = || {
        let id = next_id;
        next_id += 1;
        id
    };
    for p in [&f1, &f2, &f3] {
        let _ = sender.enqueue_outgoing_path(
            &mut alloc,
            p,
            root.to_string_lossy().to_string(),
            FileTransferPurpose::DirectSave,
            FileConflictPolicy::Rename,
            true,
        );
    }
    assert_eq!(sender.outgoing.len(), 2);
    assert_eq!(sender.pending_outgoing.len(), 1);

    // Canceling transfer 1 must emit Failed, send Cancel, and immediately pump queued transfer 3.
    let (msgs, evs) = sender.cancel_and_pump(1);
    assert!(msgs.iter().any(|m| matches!(m, ControlMsg::FileTransferCancel { id: 1 })));
    assert!(msgs.iter().any(|m| matches!(m, ControlMsg::FileTransferStart { id: 3, .. })));
    assert!(evs.iter().any(|e| matches!(
        e,
        TransferEvent::Failed {
            id: 1,
            is_upload: true,
            error,
            ..
        } if error == "canceled"
    )));
    assert!(sender.pending_outgoing.is_empty());

    // Canceling a queued transfer (before it starts) must also emit Failed.
    let f4 = root.join("f4.bin");
    fs::write(&f4, b"queued-file").unwrap();
    let _ = sender.enqueue_outgoing_path(
        &mut alloc,
        &f4,
        root.to_string_lossy().to_string(),
        FileTransferPurpose::DirectSave,
        FileConflictPolicy::Rename,
        true,
    );
    let (_, q_evs) = sender.cancel_and_pump(4);
    assert!(q_evs.iter().any(|e| matches!(
        e,
        TransferEvent::Failed {
            id: 4,
            name,
            is_upload: true,
            error,
        } if name == "f4.bin" && error == "canceled"
    )));

    // Truncating active transfer 2 mid-read must emit Finish(ok:false), remove it, and not hang.
    fs::write(&f2, b"tiny").unwrap();
    // Force EOF on the already-open handle's next chunk by shrinking file past current offset.
    let (ack_msgs, ack_evs) = sender.handle_message(ControlMsg::FileTransferAck {
        id: 2,
        next_offset: FILE_CHUNK_SIZE as u64,
    });
    assert!(ack_msgs.iter().any(|m| matches!(
        m,
        ControlMsg::FileTransferFinish { id: 2, ok: false, .. }
    )));
    assert!(ack_evs.iter().any(|e| matches!(e, TransferEvent::Failed { id: 2, .. })));
    assert!(!sender.outgoing.contains_key(&2));

    // Canceling an active incoming transfer and a pre-start download must both emit Failed.
    let mut recv = FileTransferEngine::new();
    let _ = recv.handle_message(ControlMsg::FileTransferStart {
        id: 50,
        name: "incoming.bin".into(),
        total_bytes: 100,
        dest_dir: root.to_string_lossy().to_string(),
        purpose: FileTransferPurpose::DirectSave,
        conflict: FileConflictPolicy::Rename,
    });
    let (_, inc_evs) = recv.cancel_and_pump(50);
    assert!(inc_evs.iter().any(|e| matches!(
        e,
        TransferEvent::Failed {
            id: 50,
            name,
            is_upload: false,
            error,
        } if name == "incoming.bin" && error == "canceled"
    )));

    recv.register_download_dest_with_name(51, root.clone(), "pending.bin".into());
    let (_, dl_evs) = recv.cancel_and_pump(51);
    assert!(dl_evs.iter().any(|e| matches!(
        e,
        TransferEvent::Failed {
            id: 51,
            name,
            is_upload: false,
            error,
        } if name == "pending.bin" && error == "canceled"
    )));
    assert!(recv.download_pending_names.is_empty());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn overwrite_refuses_directory_and_dir_symlink_without_bak_or_part() {
    let root = std::env::temp_dir().join(format!("relaydesk-ft-owdir-{}", uuid::Uuid::new_v4()));
    let target_dir = root.join("existing_dir");
    fs::create_dir_all(&target_dir).unwrap();
    let sentinel = target_dir.join("keep.txt");
    fs::write(&sentinel, b"KEEP-ME").unwrap();

    let dest_dir = root.to_string_lossy().to_string();
    let mut recv = FileTransferEngine::new();

    // 1. on_incoming_start rejects overwriting an existing directory before creating `.part`.
    let (msgs, evs) = recv.handle_message(ControlMsg::FileTransferStart {
        id: 1,
        name: "existing_dir".into(),
        total_bytes: 5,
        dest_dir: dest_dir.clone(),
        purpose: FileTransferPurpose::DirectSave,
        conflict: FileConflictPolicy::Overwrite,
    });
    assert!(matches!(
        msgs.first(),
        Some(ControlMsg::FileTransferFinish { id: 1, ok: false, error: Some(e) })
            if e.contains("directory")
    ));
    assert!(matches!(evs.first(), Some(TransferEvent::Failed { id: 1, .. })));
    assert_eq!(fs::read(&sentinel).unwrap(), b"KEEP-ME");
    let names: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(names, vec!["existing_dir"]);

    // 2. Direct commit_part_file also refuses overwriting an existing directory (TOCTOU guard).
    let part = make_part_path(&root, 2);
    fs::write(&part, b"payload").unwrap();
    assert!(commit_part_file(&part, &target_dir, FileConflictPolicy::Overwrite).is_err());
    let _ = fs::remove_file(&part);
    assert_eq!(fs::read(&sentinel).unwrap(), b"KEEP-ME");

    // 3. Symlink to a directory must also be rejected without hiding the link/target in `.bak`.
    #[cfg(unix)]
    {
        let link_path = root.join("dir_link");
        std::os::unix::fs::symlink(&target_dir, &link_path).unwrap();
        let (lmsgs, levs) = recv.handle_message(ControlMsg::FileTransferStart {
            id: 3,
            name: "dir_link".into(),
            total_bytes: 5,
            dest_dir,
            purpose: FileTransferPurpose::DirectSave,
            conflict: FileConflictPolicy::Overwrite,
        });
        assert!(matches!(
            lmsgs.first(),
            Some(ControlMsg::FileTransferFinish { id: 3, ok: false, error: Some(e) })
                if e.contains("directory")
        ));
        assert!(matches!(levs.first(), Some(TransferEvent::Failed { id: 3, .. })));
        let part3 = make_part_path(&root, 4);
        fs::write(&part3, b"payload").unwrap();
        assert!(commit_part_file(&part3, &link_path, FileConflictPolicy::Overwrite).is_err());
        let _ = fs::remove_file(&part3);
        assert!(fs::symlink_metadata(&link_path).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&sentinel).unwrap(), b"KEEP-ME");
        let mut after: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        after.sort();
        assert_eq!(after, vec!["dir_link", "existing_dir"]);
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn failed_clipboard_batch_cleans_up_staged_files_and_map() {
    let mut recv = FileTransferEngine::new();
    let batch_id = 77_8899u64;
    let purpose = FileTransferPurpose::ClipboardStage {
        batch_id,
        batch_total: 2,
    };

    // File 1 succeeds, file 2 cancels -> staged file 1 and batch entry must be cleaned up.
    let _ = recv.handle_message(ControlMsg::FileTransferStart {
        id: 10,
        name: "first.txt".into(),
        total_bytes: 5,
        dest_dir: String::new(),
        purpose,
        conflict: FileConflictPolicy::Rename,
    });
    let (_, evs1) = recv.handle_message(ControlMsg::FileTransferChunk {
        id: 10,
        offset: 0,
        data: b"hello".to_vec(),
    });
    let staged_first = evs1
        .into_iter()
        .find_map(|ev| match ev {
            TransferEvent::Completed { saved_path, .. } => saved_path,
            _ => None,
        })
        .expect("file 1 should stage");
    let batch_dir = staged_first.parent().unwrap().to_path_buf();
    assert!(staged_first.exists());
    assert_eq!(recv.clipboard_batches.len(), 1);

    let _ = recv.handle_message(ControlMsg::FileTransferStart {
        id: 11,
        name: "second.txt".into(),
        total_bytes: 10,
        dest_dir: String::new(),
        purpose,
        conflict: FileConflictPolicy::Rename,
    });
    let _ = recv.handle_message(ControlMsg::FileTransferCancel { id: 11 });
    assert!(!staged_first.exists());
    assert!(!batch_dir.exists());
    assert!(recv.clipboard_batches.is_empty());

    // Reverse order: file 1 fails first, file 2 arrives later -> no leaked entry or file.
    let batch_id2 = 77_9900u64;
    let purpose2 = FileTransferPurpose::ClipboardStage {
        batch_id: batch_id2,
        batch_total: 2,
    };
    let _ = recv.handle_message(ControlMsg::FileTransferStart {
        id: 20,
        name: "a.txt".into(),
        total_bytes: 10,
        dest_dir: String::new(),
        purpose: purpose2,
        conflict: FileConflictPolicy::Rename,
    });
    let _ = recv.handle_message(ControlMsg::FileTransferFinish {
        id: 20,
        ok: false,
        error: Some("aborted".into()),
    });
    let (late_msgs, late_evs) = recv.handle_message(ControlMsg::FileTransferStart {
        id: 21,
        name: "b.txt".into(),
        total_bytes: 0,
        dest_dir: String::new(),
        purpose: purpose2,
        conflict: FileConflictPolicy::Rename,
    });
    assert!(matches!(
        late_msgs.first(),
        Some(ControlMsg::FileTransferFinish { id: 21, ok: false, .. })
    ));
    assert!(late_evs.iter().all(|e| !matches!(e, TransferEvent::ClipboardFilesReady(_))));
    assert!(recv.clipboard_batches.is_empty());
}

#[test]
fn protected_paths_cover_roots_prefixes_and_unix_readonly_sets_owner_write_only() {
    for bad in [
        "__drives__",
        "C:",
        r"C:\",
        "d:/",
        r"C:\.",
        r"C:\foo\..",
        r"\\?\C:\",
        r"\\?\C:\foo\..",
        "/",
        r"\",
        "/.",
        "/tmp/..",
        "///",
    ] {
        assert!(
            is_windows_drive_root_or_virtual(bad),
            "expected protected root/virtual path for {bad:?}"
        );
    }
    for ok in [
        r"C:\Users\alice",
        r"C:\foo\..\bar",
        r"\\?\C:\Users",
        "/tmp",
        "/home/u/file.txt",
    ] {
        assert!(
            !is_windows_drive_root_or_virtual(ok),
            "unexpectedly rejected normal path {ok:?}"
        );
    }

    #[cfg(not(target_os = "windows"))]
    {
        let mut engine = FileTransferEngine::new();
        let (msgs, _) = engine.handle_message(ControlMsg::FileDeleteRequest {
            path: "/".into(),
        });
        assert!(matches!(
            msgs.first(),
            Some(ControlMsg::FileListResponse { path, error: Some(_), .. })
                if path == "/" && path != WINDOWS_DRIVES_VIRTUAL_PATH
        ));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir()
            .join(format!("relaydesk-ft-perm-{}", uuid::Uuid::new_v4()));
        let d = root.join("ro_dir");
        let f = d.join("ro.txt");
        fs::create_dir_all(&d).unwrap();
        fs::write(&f, b"x").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o555)).unwrap();
        clear_readonly_file(&f);
        clear_readonly_file(&d);
        assert_eq!(fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o644);
        assert_eq!(fs::metadata(&d).unwrap().permissions().mode() & 0o777, 0o755);
        let _ = fs::remove_dir_all(&root);
    }
}

#[test]
fn clipboard_batch_pre_start_failure_and_drop_clean_up_staged_files() {
    let mut sender = FileTransferEngine::new();
    let mut recv = FileTransferEngine::new();
    let batch_id = 88_1122u64;
    let purpose = FileTransferPurpose::ClipboardStage {
        batch_id,
        batch_total: 2,
    };

    // File 1 arrives and stages on receiver.
    let _ = recv.handle_message(ControlMsg::FileTransferStart {
        id: 1,
        name: "one.txt".into(),
        total_bytes: 3,
        dest_dir: String::new(),
        purpose,
        conflict: FileConflictPolicy::Rename,
    });
    let (_, evs1) = recv.handle_message(ControlMsg::FileTransferChunk {
        id: 1,
        offset: 0,
        data: b"abc".to_vec(),
    });
    let staged_one = evs1
        .into_iter()
        .find_map(|ev| match ev {
            TransferEvent::Completed { saved_path, .. } => saved_path,
            _ => None,
        })
        .expect("file 1 should stage");
    let batch_dir = staged_one.parent().unwrap().to_path_buf();
    assert!(staged_one.exists());

    // File 2 does not exist on sender -> emits Start(1) + Finish(ok:false) so receiver aborts.
    let mut next_id = 2u64;
    let mut alloc = || {
        let id = next_id;
        next_id += 1;
        id
    };
    let (fail_msgs, _) = sender.enqueue_outgoing_path(
        &mut alloc,
        Path::new("/nonexistent/relaydesk_missing_clip.bin"),
        String::new(),
        purpose,
        FileConflictPolicy::Rename,
        true,
    );
    assert!(fail_msgs.iter().any(|m| matches!(m, ControlMsg::FileTransferStart { id: 2, .. })));
    assert!(fail_msgs.iter().any(|m| matches!(
        m,
        ControlMsg::FileTransferFinish { id: 2, ok: false, .. }
    )));
    for m in fail_msgs {
        let _ = recv.handle_message(m);
    }
    assert!(!staged_one.exists());
    assert!(!batch_dir.exists());
    assert!(recv.clipboard_batches.is_empty());

    // Incomplete batch left on receiver must also be removed on Drop.
    let batch_id2 = 88_3344u64;
    let purpose2 = FileTransferPurpose::ClipboardStage {
        batch_id: batch_id2,
        batch_total: 2,
    };
    let _ = recv.handle_message(ControlMsg::FileTransferStart {
        id: 10,
        name: "keep_temp.txt".into(),
        total_bytes: 2,
        dest_dir: String::new(),
        purpose: purpose2,
        conflict: FileConflictPolicy::Rename,
    });
    let (_, evs2) = recv.handle_message(ControlMsg::FileTransferChunk {
        id: 10,
        offset: 0,
        data: b"hi".to_vec(),
    });
    let staged_keep = evs2
        .into_iter()
        .find_map(|ev| match ev {
            TransferEvent::Completed { saved_path, .. } => saved_path,
            _ => None,
        })
        .expect("keep_temp.txt should stage");
    let batch_dir2 = staged_keep.parent().unwrap().to_path_buf();
    assert!(staged_keep.exists());
    drop(recv);
    assert!(!staged_keep.exists());
    assert!(!batch_dir2.exists());
}

#[test]
fn peer_cancel_clears_pending_outgoing_and_finish_emits_pending_download_events() {
    // 1. Peer canceling a queued outgoing transfer removes it and emits Failed.
    let mut host = FileTransferEngine::new();
    host.pending_outgoing.push_back(PendingOutgoing {
        id: 77,
        local_path: PathBuf::from("/nonexistent"),
        remote_name: "queued.bin".into(),
        dest_dir: String::new(),
        purpose: FileTransferPurpose::DirectSave,
        conflict: FileConflictPolicy::Rename,
        is_upload: false,
    });
    let (_, evs) = host.handle_message(ControlMsg::FileTransferCancel { id: 77 });
    assert!(host.pending_outgoing.is_empty());
    assert!(matches!(
        evs.as_slice(),
        [TransferEvent::Failed { id: 77, name, .. }] if name == "queued.bin"
    ));

    // 2. Viewer receiving pre-start Finish(ok=false) or Finish(ok=true) for an empty folder
    //    emits Failed / Completed from `download_pending_names`.
    let mut viewer = FileTransferEngine::new();
    viewer.download_pending_names.insert(88, "secret.txt".into());
    let (_, fail_evs) = viewer.handle_message(ControlMsg::FileTransferFinish {
        id: 88,
        ok: false,
        error: Some("access denied".into()),
    });
    assert!(matches!(
        fail_evs.as_slice(),
        [TransferEvent::Failed { id: 88, name, error, .. }]
            if name == "secret.txt" && error == "access denied"
    ));

    viewer.download_pending_names.insert(89, "empty_dir".into());
    let (_, ok_evs) = viewer.handle_message(ControlMsg::FileTransferFinish {
        id: 89,
        ok: true,
        error: None,
    });
    assert!(matches!(
        ok_evs.as_slice(),
        [TransferEvent::Completed { id: 89, name, .. }] if name == "empty_dir"
    ));
}

#[test]
fn file_download_request_honors_overwrite_skip_and_rename_policies() {
    let root = std::env::temp_dir().join(format!("relaydesk-ft-dlpol-{}", uuid::Uuid::new_v4()));
    let remote_dir = root.join("remote");
    let local_dir = root.join("local");
    fs::create_dir_all(&remote_dir).unwrap();
    fs::create_dir_all(&local_dir).unwrap();

    let remote_file = remote_dir.join("report.txt");
    fs::write(&remote_file, b"REMOTE-V2").unwrap();
    let local_file = local_dir.join("report.txt");
    fs::write(&local_file, b"LOCAL-V1").unwrap();

    let mut host = FileTransferEngine::new();
    let mut viewer = FileTransferEngine::new_viewer_with_download_dir(local_dir.clone());

    let pump = |host: &mut FileTransferEngine,
                viewer: &mut FileTransferEngine,
                initial: Vec<ControlMsg>| {
        let mut to_viewer: VecDeque<ControlMsg> = initial.into();
        let mut to_host: VecDeque<ControlMsg> = VecDeque::new();
        for _ in 0..32 {
            while let Some(m) = to_viewer.pop_front() {
                let (replies, _) = viewer.handle_message(m);
                to_host.extend(replies);
            }
            while let Some(m) = to_host.pop_front() {
                let (replies, _) = host.handle_message(m);
                to_viewer.extend(replies);
            }
            if to_viewer.is_empty() && to_host.is_empty() {
                break;
            }
        }
    };

    // 1. Skip preserves local file unchanged.
    viewer.register_download_dest_with_name(1, local_dir.clone(), "report.txt".into());
    let (msgs, _) = host.handle_message(ControlMsg::FileDownloadRequest {
        remote_path: remote_file.to_string_lossy().to_string(),
        transfer_id: 1,
        conflict: FileConflictPolicy::Skip,
    });
    assert!(msgs.iter().any(|m| matches!(
        m,
        ControlMsg::FileTransferStart {
            id: 1,
            conflict: FileConflictPolicy::Skip,
            ..
        }
    )));
    pump(&mut host, &mut viewer, msgs);
    assert_eq!(fs::read(&local_file).unwrap(), b"LOCAL-V1");
    assert!(!local_dir.join("report (1).txt").exists());

    // 2. Rename keeps original file and writes `report (1).txt`.
    viewer.register_download_dest_with_name(2, local_dir.clone(), "report.txt".into());
    let (msgs, _) = host.handle_message(ControlMsg::FileDownloadRequest {
        remote_path: remote_file.to_string_lossy().to_string(),
        transfer_id: 2,
        conflict: FileConflictPolicy::Rename,
    });
    assert!(msgs.iter().any(|m| matches!(
        m,
        ControlMsg::FileTransferStart {
            id: 2,
            conflict: FileConflictPolicy::Rename,
            ..
        }
    )));
    pump(&mut host, &mut viewer, msgs);
    assert_eq!(fs::read(&local_file).unwrap(), b"LOCAL-V1");
    assert_eq!(
        fs::read(local_dir.join("report (1).txt")).unwrap(),
        b"REMOTE-V2"
    );

    // 3. Overwrite replaces existing local file in place.
    viewer.register_download_dest_with_name(3, local_dir.clone(), "report.txt".into());
    let (msgs, _) = host.handle_message(ControlMsg::FileDownloadRequest {
        remote_path: remote_file.to_string_lossy().to_string(),
        transfer_id: 3,
        conflict: FileConflictPolicy::Overwrite,
    });
    assert!(msgs.iter().any(|m| matches!(
        m,
        ControlMsg::FileTransferStart {
            id: 3,
            conflict: FileConflictPolicy::Overwrite,
            ..
        }
    )));
    pump(&mut host, &mut viewer, msgs);
    assert_eq!(fs::read(&local_file).unwrap(), b"REMOTE-V2");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn sanitize_path_and_filename_reject_drive_relative_colon_nul_and_traversal() {
    // Windows drive-relative paths & ADS colons must be rejected cleanly.
    assert_eq!(sanitize_filename("C:evil.txt"), "file.bin");
    assert_eq!(sanitize_filename(r"C:\dir\C:evil.txt"), "file.bin");
    assert_eq!(sanitize_filename(r"D:..\evil.dll"), "evil.dll");
    assert_eq!(sanitize_filename("note.txt:hidden_ads"), "file.bin");
    assert_eq!(sanitize_filename("C:"), "file.bin");

    assert_eq!(sanitize_relative_path("C:evil.txt"), PathBuf::from("file.bin"));
    assert_eq!(
        sanitize_relative_path(r"D:..\evil.dll"),
        PathBuf::from("file.bin")
    );
    assert_eq!(
        sanitize_relative_path("sub/C:evil.txt"),
        PathBuf::from("file.bin")
    );
    assert_eq!(
        sanitize_relative_path("dir/note.txt:ads"),
        PathBuf::from("file.bin")
    );

    // NUL bytes anywhere must be rejected cleanly.
    assert_eq!(sanitize_filename("evil\0.txt"), "file.bin");
    assert_eq!(sanitize_filename("dir\0/good.txt"), "file.bin");
    assert_eq!(
        sanitize_relative_path("evil\0.txt"),
        PathBuf::from("file.bin")
    );
    assert_eq!(
        sanitize_relative_path("dir/sub\0/file.txt"),
        PathBuf::from("file.bin")
    );

    // Traversal and absolute paths stay strictly relative without `..`, root, or drive prefix.
    let rel_trav = sanitize_relative_path("../../../../etc/passwd");
    assert_eq!(rel_trav, PathBuf::from("etc/passwd"));
    assert!(!rel_trav.is_absolute());
    let rel_abs = sanitize_relative_path("/etc/shadow");
    assert_eq!(rel_abs, PathBuf::from("etc/shadow"));
    assert!(!rel_abs.is_absolute());
    assert_eq!(sanitize_relative_path("../.."), PathBuf::from("file.bin"));
    assert_eq!(sanitize_filename(".."), "file.bin");
    assert_eq!(sanitize_filename("."), "file.bin");
}

#[test]
fn viewer_rejects_unsolicited_direct_save_targeting_external_paths_and_keeps_clipboard_isolated() {
    let root = std::env::temp_dir().join(format!("relaydesk-ft-confine-{}", uuid::Uuid::new_v4()));
    let download_root = root.join("downloads");
    let external_dir = root.join("outside_secret");
    fs::create_dir_all(&download_root).unwrap();
    fs::create_dir_all(&external_dir).unwrap();
    let sentinel = external_dir.join("authorized_keys");
    fs::write(&sentinel, b"TRUSTED-KEY").unwrap();

    let mut viewer = FileTransferEngine::new_viewer_with_download_dir(download_root.clone());

    // 1. Unsolicited DirectSave targeting `/etc`, `~/.ssh`, `../../outside`, Windows paths,
    //    or an explicit sibling directory outside `download_root` must all be rejected.
    let malicious_dests = [
        "/etc".to_string(),
        "~/.ssh".to_string(),
        "/home/victim/.ssh".to_string(),
        "../../outside_secret".to_string(),
        "sub/../../outside_secret".to_string(),
        r"C:\Windows\System32".to_string(),
        "C:evil".to_string(),
        r"\\evil-host\share".to_string(),
        "bad\0dir".to_string(),
        external_dir.to_string_lossy().to_string(),
    ];
    for (idx, bad_dest) in malicious_dests.into_iter().enumerate() {
        let id = 100 + idx as u64;
        let (msgs, evs) = viewer.handle_message(ControlMsg::FileTransferStart {
            id,
            name: "authorized_keys".into(),
            total_bytes: 16,
            dest_dir: bad_dest.clone(),
            purpose: FileTransferPurpose::DirectSave,
            conflict: FileConflictPolicy::Overwrite,
        });
        assert!(
            matches!(
                msgs.first(),
                Some(ControlMsg::FileTransferFinish { id: fid, ok: false, error: Some(_) })
                    if *fid == id
            ),
            "viewer must reject external dest_dir {bad_dest:?}, got {msgs:?}"
        );
        assert!(
            matches!(evs.first(), Some(TransferEvent::Failed { id: fid, .. }) if *fid == id),
            "viewer must emit Failed for external dest_dir {bad_dest:?}"
        );
    }
    assert_eq!(fs::read(&sentinel).unwrap(), b"TRUSTED-KEY");
    assert_eq!(fs::read_dir(&download_root).unwrap().count(), 0);

    // 2. Legitimate relative subdirectory inside `download_root` succeeds for directory downloads.
    let (ok_msgs, _) = viewer.handle_message(ControlMsg::FileTransferStart {
        id: 200,
        name: "nested/doc.txt".into(),
        total_bytes: 5,
        dest_dir: "project_a".into(),
        purpose: FileTransferPurpose::DirectSave,
        conflict: FileConflictPolicy::Rename,
    });
    assert!(ok_msgs.is_empty());
    let (fin_msgs, _) = viewer.handle_message(ControlMsg::FileTransferChunk {
        id: 200,
        offset: 0,
        data: b"hello".to_vec(),
    });
    assert!(matches!(
        fin_msgs.first(),
        Some(ControlMsg::FileTransferFinish { id: 200, ok: true, .. })
    ));
    assert_eq!(
        fs::read(download_root.join("project_a/nested/doc.txt")).unwrap(),
        b"hello"
    );

    // 3. Symlink escape inside `download_root` pointing to `external_dir` is also blocked.
    #[cfg(unix)]
    {
        let escape_link = download_root.join("escape_link");
        std::os::unix::fs::symlink(&external_dir, &escape_link).unwrap();
        let (sym_msgs, _) = viewer.handle_message(ControlMsg::FileTransferStart {
            id: 201,
            name: "escape_link/authorized_keys".into(),
            total_bytes: 5,
            dest_dir: String::new(),
            purpose: FileTransferPurpose::DirectSave,
            conflict: FileConflictPolicy::Overwrite,
        });
        assert!(matches!(
            sym_msgs.first(),
            Some(ControlMsg::FileTransferFinish { id: 201, ok: false, error: Some(_) })
        ));
        assert_eq!(fs::read(&sentinel).unwrap(), b"TRUSTED-KEY");
    }

    // 4. ClipboardStage still lands in its own dedicated unique per-batch temp dir,
    //    and consecutive batches never collide on the same staging directory.
    let b1 = next_clipboard_batch_id();
    let b2 = next_clipboard_batch_id();
    assert_ne!(b1, b2);
    let mut run_clip = |id: u64, batch_id: u64| -> PathBuf {
        let _ = viewer.handle_message(ControlMsg::FileTransferStart {
            id,
            name: "clip.txt".into(),
            total_bytes: 4,
            dest_dir: "/etc".into(), // ignored by ClipboardStage
            purpose: FileTransferPurpose::ClipboardStage {
                batch_id,
                batch_total: 1,
            },
            conflict: FileConflictPolicy::Rename,
        });
        let (_, evs) = viewer.handle_message(ControlMsg::FileTransferChunk {
            id,
            offset: 0,
            data: b"clip".to_vec(),
        });
        evs.into_iter()
            .find_map(|ev| match ev {
                TransferEvent::ClipboardFilesReady(mut paths) => paths.pop(),
                _ => None,
            })
            .expect("clipboard file should stage")
    };
    let staged1 = run_clip(301, 555);
    let staged2 = run_clip(302, 555); // Even with identical batch_id, unique UUID dir avoids collision!
    assert_ne!(staged1.parent(), staged2.parent());
    assert!(!staged1.starts_with(&download_root));
    assert!(!staged2.starts_with(&download_root));
    for p in [&staged1, &staged2] {
        let _ = fs::remove_file(p);
        if let Some(d) = p.parent() {
            let _ = fs::remove_dir(d);
        }
    }

    let _ = fs::remove_dir_all(&root);
}
