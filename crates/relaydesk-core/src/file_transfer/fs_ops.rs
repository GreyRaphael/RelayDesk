use anyhow::{Context, Result};
use relaydesk_proto::{ControlMsg, FileConflictPolicy, FileEntry};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

static PART_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Virtual path listing Windows drive roots (`C:\`, `D:\`, ...).
pub const WINDOWS_DRIVES_VIRTUAL_PATH: &str = "__drives__";

fn has_zero_normalized_depth(rest: &str) -> bool {
    let mut depth: usize = 0;
    for seg in rest.split(['/', '\\']) {
        match seg {
            "" | "." => {}
            ".." => depth = depth.saturating_sub(1),
            _ => depth += 1,
        }
    }
    depth == 0
}

/// Returns `true` for the synthetic Windows drives listing path (`"__drives__"`) or a filesystem
/// root such as `"C:"`, `"C:\\"`, `"D:/"`, `"C:\\foo\\.."`, `"\\\\?\\C:\\"`, `"/"`, `"\\"`, or
/// `"/tmp/.."`.
pub fn is_windows_drive_root_or_virtual(raw: &str) -> bool {
    let t = raw.trim();
    if t == WINDOWS_DRIVES_VIRTUAL_PATH {
        return true;
    }
    let stripped = t
        .strip_prefix(r"\\?\")
        .or_else(|| t.strip_prefix("//?/"))
        .or_else(|| t.strip_prefix(r"\\.\"))
        .or_else(|| t.strip_prefix("//./"))
        .unwrap_or(t);
    let b = stripped.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return has_zero_normalized_depth(&stripped[2..]);
    }
    if stripped.starts_with(['/', '\\']) {
        return has_zero_normalized_depth(stripped);
    }
    false
}

pub(super) fn is_under_virtual_drives(raw: &str) -> bool {
    let t = raw.trim();
    t == WINDOWS_DRIVES_VIRTUAL_PATH
        || t.starts_with("__drives__/")
        || t.starts_with("__drives__\\")
}

pub(super) fn protected_drives_error_response(
    requested_path: &str,
    message: impl Into<String>,
) -> ControlMsg {
    let mut resp = if cfg!(target_os = "windows") {
        list_directory(WINDOWS_DRIVES_VIRTUAL_PATH)
    } else {
        let trimmed = requested_path.trim();
        if trimmed.is_empty() || is_under_virtual_drives(trimmed) {
            ControlMsg::FileListResponse {
                path: String::new(),
                parent: None,
                entries: Vec::new(),
                error: None,
            }
        } else {
            // Preserve the real directory listing (e.g. `/`) when rejecting a destructive action.
            list_directory(trimmed)
        }
    };
    if let ControlMsg::FileListResponse { error, .. } = &mut resp {
        *error = Some(message.into());
    }
    resp
}


pub(super) fn make_part_path(parent_dir: &Path, id: u64) -> PathBuf {
    let seq = PART_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    parent_dir.join(format!(".rd-{}-{id}-{seq}.part", std::process::id()))
}

pub(super) fn is_directory_or_dir_link(path: &Path) -> bool {
    let Ok(sym) = fs::symlink_metadata(path) else {
        return false;
    };
    if sym.file_type().is_dir() {
        return true;
    }
    if sym.file_type().is_symlink() {
        return fs::metadata(path).is_ok_and(|m| m.is_dir());
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        if (sym.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            return true;
        }
    }
    false
}

pub(super) fn commit_part_file(
    part_path: &Path,
    final_path: &Path,
    conflict: FileConflictPolicy,
) -> std::io::Result<PathBuf> {
    let dest = if conflict == FileConflictPolicy::Rename && final_path.exists() {
        let parent = final_path.parent().unwrap_or_else(|| Path::new("."));
        let leaf = final_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "file.bin".to_string());
        unique_dest_path(parent, &leaf)
    } else {
        final_path.to_path_buf()
    };

    if conflict == FileConflictPolicy::Overwrite && is_directory_or_dir_link(&dest) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::IsADirectory,
            format!("cannot overwrite directory {}", dest.display()),
        ));
    }

    match fs::rename(part_path, &dest) {
        Ok(()) => Ok(dest),
        Err(first_err) if conflict == FileConflictPolicy::Overwrite && dest.exists() => {
            if is_directory_or_dir_link(&dest) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::IsADirectory,
                    format!("cannot overwrite directory {}", dest.display()),
                ));
            }
            // Fallback for platforms/filesystems (notably Windows with read-only targets) where
            // direct rename over an existing file fails: park the original in a sibling backup,
            // rename `.part` into place, and restore the backup if commit still fails.
            let parent = dest.parent().unwrap_or_else(|| Path::new("."));
            let seq = PART_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let backup = parent.join(format!(".rd-{}-{seq}.bak", std::process::id()));
            if fs::rename(&dest, &backup).is_err() {
                clear_readonly_file(&dest);
                fs::rename(&dest, &backup).map_err(|_| first_err)?;
            }
            match fs::rename(part_path, &dest) {
                Ok(()) => {
                    if fs::remove_file(&backup).is_err() {
                        clear_readonly_file(&backup);
                        let _ = fs::remove_file(&backup);
                    }
                    Ok(dest)
                }
                Err(commit_err) => {
                    let _ = fs::rename(&backup, &dest);
                    Err(commit_err)
                }
            }
        }
        Err(e) => Err(e),
    }
}

/// Remove a file, symlink, or directory without ever following symlinks across trees,
/// clearing any read-only permissions (common on Windows) on retry.
pub(super) fn remove_path_clearing_readonly(target: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(target)?;
    if meta.file_type().is_symlink() {
        return match fs::remove_file(target) {
            Ok(()) => Ok(()),
            Err(e) => fs::remove_dir(target).map_err(|_| e),
        };
    }
    if meta.is_dir() {
        match fs::remove_dir_all(target) {
            Ok(()) => Ok(()),
            Err(_) => {
                clear_readonly_recursive(target);
                fs::remove_dir_all(target)
            }
        }
    } else {
        match fs::remove_file(target) {
            Ok(()) => Ok(()),
            Err(_) => {
                clear_readonly_file(target);
                fs::remove_file(target)
            }
        }
    }
}

pub(super) fn clear_readonly_file(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return;
        }
        let mut perms = meta.permissions();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = perms.mode();
            if (mode & 0o200) == 0 {
                perms.set_mode(mode | 0o200);
                let _ = fs::set_permissions(path, perms);
            }
        }
        #[cfg(not(unix))]
        {
            if perms.readonly() {
                perms.set_readonly(false);
                let _ = fs::set_permissions(path, perms);
            }
        }
    }
}

pub(super) fn clear_readonly_recursive(dir: &Path) {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return;
    }
    clear_readonly_file(dir);
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let p = entry.path();
            if ft.is_dir() {
                clear_readonly_recursive(&p);
            } else {
                clear_readonly_file(&p);
            }
        }
    }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn is_dir_writable(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let probe = dir.join(format!(".relaydesk_probe_{}", std::process::id()));
    match fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

pub fn default_browse_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Ok(home) = std::env::var("USERPROFILE") {
            let p = PathBuf::from(home);
            if p.is_dir() {
                return p;
            }
        }
        PathBuf::from(r"C:\")
    }
    #[cfg(target_os = "android")]
    {
        // Android 11-16 Scoped Storage: `/storage/emulated/0/Download` may exist (`is_dir()`)
        // yet deny direct POSIX `open(O_CREAT)` with EACCES. Verify actual writability before
        // picking it, falling back cleanly to the app's writable downloads directory.
        for candidate in [
            PathBuf::from("/storage/emulated/0/Download"),
            PathBuf::from("/storage/emulated/0"),
        ] {
            if is_dir_writable(&candidate) {
                return candidate;
            }
        }
        if let Some(dir) = crate::config::AppConfig::app_data_dir_override() {
            let dl = dir.join("downloads");
            let _ = std::fs::create_dir_all(&dl);
            if is_dir_writable(&dl) {
                return dl;
            }
            if is_dir_writable(&dir) {
                return dir;
            }
        }
        std::env::temp_dir()
    }
    #[cfg(not(any(target_os = "windows", target_os = "android")))]
    {
        if let Ok(home) = std::env::var("HOME") {
            let p = PathBuf::from(home);
            if p.is_dir() {
                return p;
            }
        }
        PathBuf::from("/")
    }
}

pub fn default_downloads_dir() -> PathBuf {
    #[cfg(target_os = "android")]
    {
        default_browse_dir()
    }
    #[cfg(not(target_os = "android"))]
    {
        let dl = default_browse_dir().join("Downloads");
        if dl.is_dir() {
            dl
        } else {
            default_browse_dir()
        }
    }
}

pub fn list_directory(raw_path: &str) -> ControlMsg {
    let trimmed = raw_path.trim();
    #[cfg(target_os = "windows")]
    if trimmed == WINDOWS_DRIVES_VIRTUAL_PATH {
        let mut entries = Vec::new();
        for letter in b'A'..=b'Z' {
            let root = format!("{}:\\", letter as char);
            if Path::new(&root).exists() {
                entries.push(FileEntry {
                    name: root.clone(),
                    path: root,
                    is_dir: true,
                    size: 0,
                    modified_unix: 0,
                });
            }
        }
        return ControlMsg::FileListResponse {
            path: WINDOWS_DRIVES_VIRTUAL_PATH.to_string(),
            parent: None,
            entries,
            error: None,
        };
    }

    let dir = if trimmed.is_empty() {
        default_browse_dir()
    } else {
        PathBuf::from(trimmed)
    };

    let parent = match dir.parent() {
        Some(p) if p != dir => Some(p.to_string_lossy().to_string()),
        _ => {
            #[cfg(target_os = "windows")]
            {
                Some(WINDOWS_DRIVES_VIRTUAL_PATH.to_string())
            }
            #[cfg(not(target_os = "windows"))]
            {
                None
            }
        }
    };

    match read_dir_entries(&dir) {
        Ok(entries) => ControlMsg::FileListResponse {
            path: dir.to_string_lossy().to_string(),
            parent,
            entries,
            error: None,
        },
        Err(e) => ControlMsg::FileListResponse {
            path: dir.to_string_lossy().to_string(),
            parent,
            entries: Vec::new(),
            error: Some(e.to_string()),
        },
    }
}

fn read_dir_entries(dir: &Path) -> Result<Vec<FileEntry>> {
    let mut entries = Vec::new();
    let rd = fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))?;
    for item in rd.flatten() {
        let path = item.path();
        let name = item.file_name().to_string_lossy().to_string();
        let meta = match item.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let modified_unix = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        entries.push(FileEntry {
            name,
            path: path.to_string_lossy().to_string(),
            is_dir: meta.is_dir(),
            size: if meta.is_dir() { 0 } else { meta.len() },
            modified_unix,
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    Ok(entries)
}

/// Strip directory components so a malicious or cross-OS filename cannot escape `dest_dir`.
pub fn sanitize_filename(raw: &str) -> String {
    let candidate = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("file.bin")
        .trim();
    if candidate.is_empty() || candidate == "." || candidate == ".." {
        "file.bin".to_string()
    } else {
        candidate.to_string()
    }
}

/// Sanitize a relative subpath (e.g. `folder/sub/file.txt`), removing root prefixes, drive letters,
/// and `..` traversal components so directory transfers stay strictly inside `dest_dir`.
pub fn sanitize_relative_path(raw: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for seg in raw.split(['/', '\\']) {
        let s = seg.trim();
        if s.is_empty() || s == "." || s == ".." {
            continue;
        }
        // Reject Windows drive letter segments like `C:`.
        if s.len() == 2 && s.as_bytes()[0].is_ascii_alphabetic() && s.as_bytes()[1] == b':' {
            continue;
        }
        out.push(s);
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("file.bin")
    } else {
        out
    }
}

pub(super) fn collect_dir_recursive(
    dir: &Path,
    rel_prefix: &str,
    files: &mut Vec<(PathBuf, String)>,
    empty_dirs: &mut Vec<String>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    let mut has_child = false;
    for item in entries {
        let path = item.path();
        let name = item.file_name().to_string_lossy().to_string();
        let child_rel = format!("{rel_prefix}/{name}");
        let Ok(ft) = item.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        has_child = true;
        if ft.is_dir() {
            collect_dir_recursive(&path, &child_rel, files, empty_dirs);
        } else if ft.is_file() {
            files.push((path, child_rel));
        }
    }
    if !has_child {
        empty_dirs.push(rel_prefix.to_string());
    }
}

pub(super) fn unique_dest_path(dir: &Path, name: &str) -> PathBuf {
    let initial = dir.join(name);
    if !initial.exists() {
        return initial;
    }
    let stem = Path::new(name)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| name.to_string());
    let ext = Path::new(name)
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    for i in 1..1000 {
        let candidate = dir.join(format!("{stem} ({i}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    initial
}

