use crate::icons::Icon;
use crate::theme::Palette;
use nsh_core::prelude::*;
use relaydesk_proto::FileEntry;
use std::path::PathBuf;
pub(super) fn entry_icon_style(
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

pub(super) fn format_entry_subtitle(entry: &FileEntry, is_drive: bool, tr: crate::i18n::Tr) -> String {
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
pub(super) fn format_unix_date(ts: u64) -> Option<String> {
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
pub(super) fn validate_remote_entry_name(raw: &str) -> Result<String, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty");
    }
    if trimmed == "." || trimmed == ".." || trimmed.contains(['/', '\\', '\0']) {
        return Err("invalid");
    }
    Ok(trimmed.to_string())
}


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UploadDestError {
    VirtualDrives,
    Empty,
}

pub(super) fn validate_upload_dest(dest: &str) -> Result<String, UploadDestError> {
    let trimmed = dest.trim();
    if trimmed.is_empty() {
        return Err(UploadDestError::Empty);
    }
    if trimmed == relaydesk_core::file_transfer::WINDOWS_DRIVES_VIRTUAL_PATH {
        return Err(UploadDestError::VirtualDrives);
    }
    Ok(dest.to_string())
}


pub(super) fn build_mkdir_target_path(cur: &str, name: &str) -> Option<String> {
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


pub(super) fn format_file_size(bytes: u64) -> String {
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

pub(super) fn join_remote_child(base: &str, child: &str) -> String {
    let sep = if base.contains('\\') { '\\' } else { '/' };
    if base.is_empty() || base == "/" {
        format!("/{child}")
    } else if base.ends_with('/') || base.ends_with('\\') {
        format!("{base}{child}")
    } else {
        format!("{base}{sep}{child}")
    }
}

pub(super) fn join_remote_sibling(old_path: &str, new_name: &str) -> String {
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

pub(super) fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    if let Ok(parsed) = url::Url::parse(uri)
        && parsed.scheme() == "file" {
            return parsed.to_file_path().ok();
        }
    let p = PathBuf::from(uri);
    p.exists().then_some(p)
}

static UPLOAD_STAGE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PickedUploadError {
    TooLarge { name: String, len: u64 },
    WriteFailed(String),
}

pub(super) fn validate_picked_file_status(f: &nsh_core::picker::PickedFile) -> Result<(), PickedUploadError> {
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

pub(super) fn picked_upload_base_dir() -> PathBuf {
    crate::state::picked_upload_base_dir()
}

pub(super) fn sanitize_upload_filename(raw: &str) -> String {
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

pub(super) fn write_picked_file_sync(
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

}
