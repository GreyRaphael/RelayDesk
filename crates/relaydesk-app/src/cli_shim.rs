//! Thin Windows console-subsystem wrapper packaged as `relaydesk-app.com` beside
//! `relaydesk-app.exe` (Visual Studio `devenv.com` pattern).
//!
//! Because `relaydesk-app.exe` uses `windows_subsystem = "windows"` so Explorer launches never
//! flash a black console window, Windows shells (PowerShell / CMD) do not wait for `.exe` and
//! immediately print the next prompt. Windows `PATHEXT` resolves `.com` before `.exe`, so typing
//! `.\relaydesk-app -h` or `.\relaydesk-app --host-only` hits this console-subsystem PE binary:
//! - With no arguments: spawns `relaydesk-app.exe` detached and returns immediately.
//! - With CLI arguments: spawns `relaydesk-app.exe` inheriting stdio (console, pipe, or file),
//!   forwards Ctrl+C cleanly to the child, waits until exit, and propagates its exact exit code.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Resolve the sibling `relaydesk-app.exe` next to this wrapper binary (`relaydesk-app.com` or
/// `relaydesk-app-cli.exe`), returning `None` if it would point back to itself.
fn resolve_sibling_exe(current_exe: &Path) -> Option<PathBuf> {
    let stem = current_exe.file_stem()?.to_string_lossy();
    let target = if stem.len() > 4 && stem[stem.len() - 4..].eq_ignore_ascii_case("-cli") {
        let base = &stem[..stem.len() - 4];
        current_exe.with_file_name(format!("{base}.exe"))
    } else {
        current_exe.with_extension("exe")
    };
    (target != current_exe).then_some(target)
}

/// Bare invocation (`.\relaydesk-app`) launches the GUI detached; any CLI argument waits
/// synchronously so help text, logs, errors, Ctrl+C, and exit codes stay attached to the shell.
fn should_wait_for_child(args: &[OsString]) -> bool {
    !args.is_empty()
}

/// Named Win32 manual-reset event signaled on Ctrl+C / Ctrl+Break / console close so a
/// GUI-subsystem child (`relaydesk-app.exe`) wakes up reliably even when Windows Terminal /
/// `conhost` does not forward `CTRL_C_EVENT` across `AttachConsole`.
fn cli_stop_event_name(pid: u32) -> String {
    format!("Local\\RelayDeskCliStop_{pid}")
}

#[cfg(target_os = "windows")]
fn main() {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    const CTRL_CLOSE_EVENT: u32 = 2;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;

    #[repr(C)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    struct JobGuard(*mut c_void);

    impl Drop for JobGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct EventGuard(*mut c_void);

    impl Drop for EventGuard {
        fn drop(&mut self) {
            STOP_EVENT_HANDLE.store(0, Ordering::Release);
            if !self.0.is_null() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(
            handler_routine: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
        fn CreateEventW(
            lp_event_attributes: *mut c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> *mut c_void;
        fn SetEvent(h_event: *mut c_void) -> i32;
        fn CreateJobObjectW(security_attributes: *mut c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            job: *mut c_void,
            info_class: i32,
            info: *const c_void,
            info_len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    static CTRL_C_COUNT: AtomicUsize = AtomicUsize::new(0);
    static STOP_EVENT_HANDLE: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "system" fn handle_ctrl_c_and_break(ctrl_type: u32) -> i32 {
        if matches!(
            ctrl_type,
            CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT
        ) {
            let ev = STOP_EVENT_HANDLE.load(Ordering::Acquire) as *mut c_void;
            if !ev.is_null() {
                unsafe {
                    let _ = SetEvent(ev);
                }
            }
        }
        if ctrl_type == CTRL_C_EVENT || ctrl_type == CTRL_BREAK_EVENT {
            // Keep the shim alive on the first Ctrl+C / Ctrl+Break so `relaydesk-app.exe` can
            // shut down gracefully and release ports before PowerShell reprints its prompt.
            // A watchdog ensures the shim never hangs if a subcommand ignores the stop event,
            // and a second Ctrl+C terminates immediately via the OS + Kill-On-Close Job Object.
            let prev = CTRL_C_COUNT.fetch_add(1, Ordering::Relaxed);
            if prev == 0 {
                let _ = std::thread::spawn(|| {
                    std::thread::sleep(std::time::Duration::from_secs(3));
                    std::process::exit(130);
                });
                return 1;
            }
            return 0;
        }
        0
    }

    fn bind_child_to_kill_on_close_job(child_handle: *mut c_void) -> Option<JobGuard> {
        unsafe {
            let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let guard = JobGuard(job);
            let mut info: JobObjectExtendedLimitInformation = std::mem::zeroed();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                (&raw const info).cast::<c_void>(),
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            );
            if ok == 0 || AssignProcessToJobObject(job, child_handle) == 0 {
                return None;
            }
            Some(guard)
        }
    }

    let current_exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("relaydesk-app: failed to determine executable path: {e}");
            std::process::exit(1);
        }
    };
    let Some(target_exe) = resolve_sibling_exe(&current_exe) else {
        eprintln!(
            "relaydesk-app: refusing recursive launch of '{}'",
            current_exe.display()
        );
        std::process::exit(1);
    };
    if !target_exe.is_file() {
        eprintln!(
            "relaydesk-app: sibling GUI executable not found at '{}'",
            target_exe.display()
        );
        std::process::exit(1);
    }

    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if !should_wait_for_child(&args) {
        if let Err(e) = Command::new(&target_exe)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            eprintln!(
                "relaydesk-app: failed to launch '{}': {e}",
                target_exe.display()
            );
            std::process::exit(1);
        }
        return;
    }

    let stop_event_name = cli_stop_event_name(std::process::id());
    let stop_event_w: Vec<u16> = stop_event_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let raw_stop_event =
        unsafe { CreateEventW(std::ptr::null_mut(), 1, 0, stop_event_w.as_ptr()) };
    let _stop_event_guard = if raw_stop_event.is_null() {
        None
    } else {
        STOP_EVENT_HANDLE.store(raw_stop_event as usize, Ordering::Release);
        Some(EventGuard(raw_stop_event))
    };

    let mut cmd = Command::new(&target_exe);
    cmd.args(&args).env("RELAYDESK_CLI_SHIM", "1");
    if _stop_event_guard.is_some() {
        cmd.env("RELAYDESK_CLI_STOP_EVENT", &stop_event_name);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!(
                "relaydesk-app: failed to launch '{}': {e}",
                target_exe.display()
            );
            std::process::exit(1);
        }
    };

    // Ensure closing the terminal window, killing this shim, or pressing Ctrl+C twice never
    // leaves an orphaned `relaydesk-app.exe --host-only` holding TCP port 21121.
    let _job = bind_child_to_kill_on_close_job(child.as_raw_handle());

    // Install after spawn so the child inherits default console ctrl handling and receives
    // CTRL_C_EVENT normally once it attaches to this console.
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(handle_ctrl_c_and_break), 1);
    }

    match child.wait() {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(e) => {
            eprintln!("relaydesk-app: failed waiting for child process: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn main() {
    let _ = (resolve_sibling_exe, should_wait_for_child, cli_stop_event_name);
    eprintln!("relaydesk-app-cli is a Windows-only console wrapper; run `relaydesk-app` directly.");
    std::process::exit(1);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_sibling_exe_maps_com_and_cli_suffix_without_self_loop() {
        assert_eq!(
            resolve_sibling_exe(Path::new("D:/Soft/relaydesk/relaydesk-app.com")),
            Some(PathBuf::from("D:/Soft/relaydesk/relaydesk-app.exe"))
        );
        assert_eq!(
            resolve_sibling_exe(Path::new("D:/Soft/relaydesk/relaydesk-app.COM")),
            Some(PathBuf::from("D:/Soft/relaydesk/relaydesk-app.exe"))
        );
        assert_eq!(
            resolve_sibling_exe(Path::new("target/release/relaydesk-app-cli.exe")),
            Some(PathBuf::from("target/release/relaydesk-app.exe"))
        );
        assert_eq!(
            resolve_sibling_exe(Path::new("D:/Soft/relaydesk/relaydesk-app.exe")),
            None
        );
    }

    #[test]
    fn should_wait_only_when_cli_args_present() {
        assert!(!should_wait_for_child(&[]));
        assert!(should_wait_for_child(&[OsString::from("-h")]));
        assert!(should_wait_for_child(&[
            OsString::from("--host-only"),
            OsString::from("--log-level"),
            OsString::from("debug"),
        ]));
    }

    #[test]
    fn cli_stop_event_name_includes_pid() {
        assert_eq!(cli_stop_event_name(1234), "Local\\RelayDeskCliStop_1234");
    }
}
