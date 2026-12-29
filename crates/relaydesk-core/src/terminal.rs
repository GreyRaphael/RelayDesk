use relaydesk_proto::ControlMsg;
use std::collections::HashMap;
use std::path::Path;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use std::sync::mpsc::SyncSender;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

#[cfg(not(any(target_os = "android", target_os = "ios")))]
const PTY_READ_CHUNK: usize = 4096;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const PTY_WRITE_QUEUE: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PtyWriteError {
    /// Transient backpressure: input queue is temporarily full; keep the PTY alive.
    Full,
    /// Terminal input pipe is gone / writer thread exited.
    Closed(String),
}

use crate::send_ctrl_reliable;

/// Host-side native PTY manager (direct Windows ConPTY on Windows, `portable-pty` openpty on Unix).
pub struct HostTerminalManager {
    sessions: HashMap<u32, ActivePty>,
    ctrl_out: mpsc::Sender<ControlMsg>,
}

impl HostTerminalManager {
    pub fn new(ctrl_out: mpsc::Sender<ControlMsg>) -> Self {
        Self {
            sessions: HashMap::new(),
            ctrl_out,
        }
    }

    pub fn open(&mut self, id: u32, cols: u16, rows: u16) {
        self.close(id);
        let cols = cols.clamp(10, 500);
        let rows = rows.clamp(4, 500);
        match spawn_platform_pty(id, cols, rows, self.ctrl_out.clone()) {
            Ok(active) => {
                self.sessions.insert(id, active);
                info!(id, cols, rows, "opened remote PTY terminal");
            }
            Err(e) => {
                warn!(id, error = %e, "failed to open remote PTY terminal");
                send_ctrl_reliable(
                    &self.ctrl_out,
                    ControlMsg::TerminalClosed {
                        id,
                        exit_code: None,
                        error: Some(e.to_string()),
                    },
                );
            }
        }
    }

    pub fn write(&mut self, id: u32, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let Some(pty) = self.sessions.get_mut(&id) else {
            return;
        };
        match pty.write(data.to_vec()) {
            Ok(()) => {}
            Err(PtyWriteError::Full) => {
                // Transient backpressure must never kill a live shell; keep the PTY open.
                warn!(id, len = data.len(), "PTY input queue full; dropping chunk without closing shell");
            }
            Err(PtyWriteError::Closed(err)) => {
                debug!(id, error = %err, "PTY input pipe closed");
                self.close(id);
                send_ctrl_reliable(
                    &self.ctrl_out,
                    ControlMsg::TerminalClosed {
                        id,
                        exit_code: None,
                        error: Some(err),
                    },
                );
            }
        }
    }

    pub fn resize(&mut self, id: u32, cols: u16, rows: u16) {
        if let Some(pty) = self.sessions.get_mut(&id) {
            let cols = cols.clamp(10, 500);
            let rows = rows.clamp(4, 500);
            if let Err(e) = pty.resize(cols, rows) {
                debug!(id, cols, rows, error = %e, "PTY resize failed");
            }
        }
    }

    pub fn close(&mut self, id: u32) {
        if let Some(mut pty) = self.sessions.remove(&id) {
            pty.shutdown();
            debug!(id, "closed remote PTY terminal");
        }
    }

    pub fn close_all(&mut self) {
        for (id, mut pty) in self.sessions.drain() {
            pty.shutdown();
            debug!(id, "closed remote PTY terminal on session teardown");
        }
    }
}

impl Drop for HostTerminalManager {
    fn drop(&mut self) {
        self.close_all();
    }
}

/// Pure helpers shared across platforms (and unit-tested on Linux) for Windows shell selection,
/// command-line formatting, and sorted UTF-16 environment block construction.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct WindowsShellLaunch {
    program: String,
    cmdline: String,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn quote_windows_exe(exe: &str) -> String {
    if exe.contains([' ', '\t']) && !(exe.starts_with('"') && exe.ends_with('"')) {
        format!("\"{exe}\"")
    } else {
        exe.to_string()
    }
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn windows_shell_cmdline(exe: &str) -> String {
    // Split on both `\` and `/` so Windows paths are parsed identically on Linux unit tests.
    let base = exe
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(exe)
        .to_ascii_lowercase();
    let quoted_exe = quote_windows_exe(exe);
    match base.as_str() {
        "pwsh.exe" | "pwsh" | "powershell.exe" | "powershell" => {
            // Configure UTF-8 without BOM so Chinese/CJK and ANSI output work cleanly on
            // Chinese Windows 10 (whose default OEM codepage is CP936/GBK). Wrap the entire
            // init block in `try/catch` so restricted environments still reach the prompt.
            format!(
                "{quoted_exe} -NoLogo -NoExit -Command \"try {{ chcp.com 65001 > $null; $utf8 = New-Object System.Text.UTF8Encoding $false; [Console]::InputEncoding = $utf8; [Console]::OutputEncoding = $utf8; $OutputEncoding = $utf8 }} catch {{}}\""
            )
        }
        "cmd.exe" | "cmd" => format!("{quoted_exe} /K chcp 65001 >NUL"),
        _ => quoted_exe,
    }
}

/// Build an ordered list of Windows shell launch candidates without spawning any probe subprocess.
/// Checks PowerShell 7 -> Windows PowerShell 5.1 -> `ComSpec` / `cmd.exe`, deduplicating entries.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn build_windows_shell_candidates<F>(
    program_files: Option<&str>,
    system_root: Option<&str>,
    comspec: Option<&str>,
    mut exists: F,
) -> Vec<WindowsShellLaunch>
where
    F: FnMut(&str) -> bool,
{
    let mut raw_paths: Vec<String> = Vec::new();

    if let Some(pf) = program_files.filter(|s| !s.trim().is_empty()) {
        raw_paths.push(format!(r"{}\PowerShell\7\pwsh.exe", pf.trim_end_matches(['\\', '/'])));
    }
    raw_paths.push(r"C:\Program Files\PowerShell\7\pwsh.exe".to_string());

    if let Some(sr) = system_root.filter(|s| !s.trim().is_empty()) {
        raw_paths.push(format!(
            r"{}\System32\WindowsPowerShell\v1.0\powershell.exe",
            sr.trim_end_matches(['\\', '/'])
        ));
    }
    raw_paths.push(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe".to_string());

    if let Some(cs) = comspec.filter(|s| !s.trim().is_empty()) {
        raw_paths.push(cs.to_string());
    }
    if let Some(sr) = system_root.filter(|s| !s.trim().is_empty()) {
        raw_paths.push(format!(
            r"{}\System32\cmd.exe",
            sr.trim_end_matches(['\\', '/'])
        ));
    }
    raw_paths.push(r"C:\Windows\System32\cmd.exe".to_string());

    let mut out = Vec::new();
    let mut seen_lower: Vec<String> = Vec::new();
    for path in raw_paths {
        let key = path.to_ascii_lowercase();
        if seen_lower.contains(&key) {
            continue;
        }
        if exists(&path) {
            seen_lower.push(key);
            let cmdline = windows_shell_cmdline(&path);
            out.push(WindowsShellLaunch {
                program: path,
                cmdline,
            });
        }
    }

    if out.is_empty() {
        let fallback = comspec
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("cmd.exe")
            .to_string();
        let cmdline = windows_shell_cmdline(&fallback);
        out.push(WindowsShellLaunch {
            program: fallback,
            cmdline,
        });
    }
    out
}

/// Build a Windows `CREATE_UNICODE_ENVIRONMENT` UTF-16 environment block sorted case-insensitively
/// by variable name and terminated with a double NUL.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn build_windows_env_block<I, K, V>(base: I, overrides: &[(&str, &str)]) -> Vec<u16>
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<String>,
    V: Into<String>,
{
    use std::collections::BTreeMap;

    let mut map: BTreeMap<String, (String, String)> = BTreeMap::new();
    for (k, v) in base {
        let key = k.into();
        if key.is_empty() {
            continue;
        }
        map.insert(key.to_ascii_uppercase(), (key, v.into()));
    }
    for &(k, v) in overrides {
        if k.is_empty() {
            continue;
        }
        map.insert(k.to_ascii_uppercase(), (k.to_string(), v.to_string()));
    }

    let mut block: Vec<u16> = Vec::new();
    for (k, v) in map.into_values() {
        block.extend(k.encode_utf16());
        block.push(b'=' as u16);
        block.extend(v.encode_utf16());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

// ============================================================================
// Windows native ConPTY backend (windows 0.61)
// ============================================================================
//
// Why direct Win32 ConPTY instead of `portable-pty 0.9.0` on Windows:
// 1. `portable-pty 0.9.0` passes `PSEUDOCONSOLE_INHERIT_CURSOR | PSEUDOCONSOLE_RESIZE_QUIRK |
//    PSEUDOCONSOLE_WIN32_INPUT_MODE` (0x7) unconditionally to `CreatePseudoConsole`. On Windows 10
//    inbox `kernel32.dll`, unrecognized flag bits cause `E_INVALIDARG (0x80070057)`, while
//    `PSEUDOCONSOLE_INHERIT_CURSOR` forces ConPTY to emit `ESC[6n` and block waiting for a reply,
//    and `PSEUDOCONSOLE_WIN32_INPUT_MODE` alters input serialization away from standard VT100.
//    Calling `CreatePseudoConsole(..., dwFlags = 0)` works reliably across all Win10 1809+ / Win11.
// 2. Dynamic `GetProcAddress` with `extern "system"` guarantees proper calling convention on both
//    x64 and x86 and avoids failing binary load on pre-1809 systems.
// 3. Dedicated writer thread + child-exit watcher + draining reader thread completely prevent
//    Windows 10's synchronous `ClosePseudoConsole` teardown deadlock and deliver real exit codes.
#[cfg(target_os = "windows")]
mod platform {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use std::time::Duration;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, STILL_ACTIVE};
    use windows::Win32::Storage::FileSystem::{
        FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType, ReadFile, WriteFile,
    };
    use windows::Win32::System::Console::{
        COORD, GetStdHandle, HPCON, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::Win32::System::Pipes::CreatePipe;
    use windows::Win32::System::Threading::{
        CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
        EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
        InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
        PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
        STARTUPINFOEXW, STARTUPINFOW, TerminateProcess, UpdateProcThreadAttribute,
        WaitForSingleObject,
    };
    use windows::core::{HRESULT, PCWSTR, PWSTR, s, w};

    type CreatePseudoConsoleFn =
        unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> HRESULT;
    type ResizePseudoConsoleFn = unsafe extern "system" fn(HPCON, COORD) -> HRESULT;
    type ClosePseudoConsoleFn = unsafe extern "system" fn(HPCON);

    #[derive(Clone, Copy)]
    struct ConPtyApi {
        create: CreatePseudoConsoleFn,
        resize: ResizePseudoConsoleFn,
        close: ClosePseudoConsoleFn,
    }

    fn conpty_api() -> anyhow::Result<ConPtyApi> {
        static API: OnceLock<Result<ConPtyApi, String>> = OnceLock::new();
        API.get_or_init(|| unsafe {
            let module = GetModuleHandleW(w!("kernel32.dll"))
                .map_err(|e| format!("GetModuleHandleW(kernel32.dll) failed: {e}"))?;
            let create = GetProcAddress(module, s!("CreatePseudoConsole")).ok_or_else(|| {
                "Windows ConPTY requires Windows 10 1809 (Build 17763) or newer".to_string()
            })?;
            let resize = GetProcAddress(module, s!("ResizePseudoConsole"))
                .ok_or_else(|| "ResizePseudoConsole not found in kernel32.dll".to_string())?;
            let close = GetProcAddress(module, s!("ClosePseudoConsole"))
                .ok_or_else(|| "ClosePseudoConsole not found in kernel32.dll".to_string())?;
            Ok(ConPtyApi {
                create: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    CreatePseudoConsoleFn,
                >(create),
                resize: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    ResizePseudoConsoleFn,
                >(resize),
                close: std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    ClosePseudoConsoleFn,
                >(close),
            })
        })
        .clone()
        .map_err(|msg| anyhow::anyhow!(msg))
    }

    struct OwnedWinHandle(HANDLE);

    unsafe impl Send for OwnedWinHandle {}
    unsafe impl Sync for OwnedWinHandle {}

    impl OwnedWinHandle {
        fn raw(&self) -> HANDLE {
            self.0
        }
    }

    impl Drop for OwnedWinHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct OwnedHpcon {
        hpc: HPCON,
        api: ConPtyApi,
    }

    unsafe impl Send for OwnedHpcon {}

    impl OwnedHpcon {
        fn resize(&self, cols: u16, rows: u16) -> anyhow::Result<()> {
            let coord = COORD {
                X: cols as i16,
                Y: rows as i16,
            };
            let hr = unsafe { (self.api.resize)(self.hpc, coord) };
            hr.ok()
                .map_err(|e| anyhow::anyhow!("ResizePseudoConsole({cols}x{rows}) failed: {e}"))
        }
    }

    impl Drop for OwnedHpcon {
        fn drop(&mut self) {
            if !self.hpc.is_invalid() {
                unsafe {
                    (self.api.close)(self.hpc);
                }
            }
        }
    }

    struct ProcThreadAttrList {
        // Store in usize words so the attribute list buffer is always pointer-aligned.
        buf: Vec<usize>,
    }

    impl ProcThreadAttrList {
        fn with_pseudoconsole(hpc: HPCON) -> anyhow::Result<Self> {
            let mut bytes_required: usize = 0;
            unsafe {
                let _ = InitializeProcThreadAttributeList(None, 1, None, &mut bytes_required);
            }
            anyhow::ensure!(
                bytes_required > 0,
                "InitializeProcThreadAttributeList returned 0 required bytes"
            );
            let words = bytes_required.div_ceil(std::mem::size_of::<usize>());
            let mut buf = vec![0usize; words];
            let ptr = LPPROC_THREAD_ATTRIBUTE_LIST(buf.as_mut_ptr().cast());
            unsafe {
                InitializeProcThreadAttributeList(Some(ptr), 1, None, &mut bytes_required)
                    .map_err(|e| {
                        anyhow::anyhow!("InitializeProcThreadAttributeList failed: {e}")
                    })?;
            }
            let mut list = Self { buf };
            unsafe {
                // Note: Win32 PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE expects the HPCON handle value
                // itself passed directly as lpValue (NOT a pointer to HPCON).
                UpdateProcThreadAttribute(
                    list.as_mut_ptr(),
                    0,
                    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                    Some(hpc.0 as *const c_void),
                    std::mem::size_of::<HPCON>(),
                    None,
                    None,
                )
                .map_err(|e| {
                    anyhow::anyhow!("UpdateProcThreadAttribute(PSEUDOCONSOLE) failed: {e}")
                })?;
            }
            Ok(list)
        }

        fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
            LPPROC_THREAD_ATTRIBUTE_LIST(self.buf.as_mut_ptr().cast())
        }
    }

    impl Drop for ProcThreadAttrList {
        fn drop(&mut self) {
            unsafe {
                DeleteProcThreadAttributeList(self.as_mut_ptr());
            }
        }
    }

    pub struct ActivePty {
        hpcon: Arc<Mutex<Option<OwnedHpcon>>>,
        input_tx: Option<SyncSender<Vec<u8>>>,
        child: Arc<OwnedWinHandle>,
        closing: Arc<AtomicBool>,
        reader_done: Arc<(Mutex<bool>, Condvar)>,
    }

    impl ActivePty {
        pub(crate) fn write(&mut self, data: Vec<u8>) -> Result<(), PtyWriteError> {
            let tx = self
                .input_tx
                .as_ref()
                .ok_or_else(|| PtyWriteError::Closed("PTY input writer is closed".into()))?;
            match tx.try_send(data) {
                Ok(()) => Ok(()),
                Err(std::sync::mpsc::TrySendError::Full(_)) => Err(PtyWriteError::Full),
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    Err(PtyWriteError::Closed("PTY input pipe closed".into()))
                }
            }
        }

        #[cfg(test)]
        pub(crate) fn replace_input_tx_for_test(&mut self, tx: SyncSender<Vec<u8>>) {
            self.input_tx = Some(tx);
        }

        pub fn resize(&mut self, cols: u16, rows: u16) -> anyhow::Result<()> {
            let guard = self
                .hpcon
                .lock()
                .map_err(|_| anyhow::anyhow!("PTY lock poisoned"))?;
            if let Some(hpcon) = guard.as_ref() {
                hpcon.resize(cols, rows)?;
            }
            Ok(())
        }

        pub fn shutdown(&mut self) {
            self.closing.store(true, Ordering::Release);
            if let Ok(mut done) = self.reader_done.0.lock() {
                *done = true;
                self.reader_done.1.notify_all();
            }
            // Closing input_tx exits the writer thread and closes the master stdin pipe.
            self.input_tx.take();
            unsafe {
                let _ = TerminateProcess(self.child.raw(), 1);
            }
            // Drop HPCON off-thread if still open so ClosePseudoConsole never stalls the Tokio
            // control loop while the reader thread drains remaining bytes until ERROR_BROKEN_PIPE.
            if let Some(hpcon) = self.hpcon.lock().ok().and_then(|mut g| g.take()) {
                std::thread::spawn(move || drop(hpcon));
            }
        }
    }

    /// Check whether the current process has any redirected (pipe/file) standard I/O handle.
    fn parent_has_redirected_stdio() -> bool {
        for std_id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            if let Ok(h) = unsafe { GetStdHandle(std_id) } {
                let ft = unsafe { GetFileType(h) };
                if ft == FILE_TYPE_PIPE || ft == FILE_TYPE_DISK {
                    return true;
                }
            }
        }
        false
    }

    fn resolve_windows_cwd() -> Option<PathBuf> {
        if let Ok(home) = std::env::var("USERPROFILE") {
            let p = PathBuf::from(home);
            if p.is_dir() {
                return Some(p);
            }
        }
        if let Ok(drive) = std::env::var("SystemDrive") {
            let p = PathBuf::from(format!("{}\\", drive.trim_end_matches(['\\', '/'])));
            if p.is_dir() {
                return Some(p);
            }
        }
        None
    }

    pub fn spawn_platform_pty(
        id: u32,
        cols: u16,
        rows: u16,
        tx: mpsc::Sender<ControlMsg>,
    ) -> anyhow::Result<ActivePty> {
        let api = conpty_api()?;

        // Create non-inheritable anonymous pipes for ConPTY stdin/stdout.
        let mut pty_in_read = HANDLE::default();
        let mut pty_in_write = HANDLE::default();
        unsafe { CreatePipe(&mut pty_in_read, &mut pty_in_write, None, 0) }
            .map_err(|e| anyhow::anyhow!("CreatePipe(stdin) failed: {e}"))?;
        let pty_in_read = OwnedWinHandle(pty_in_read);
        let master_in_write = OwnedWinHandle(pty_in_write);

        let mut pty_out_read = HANDLE::default();
        let mut pty_out_write = HANDLE::default();
        unsafe { CreatePipe(&mut pty_out_read, &mut pty_out_write, None, 0) }
            .map_err(|e| anyhow::anyhow!("CreatePipe(stdout) failed: {e}"))?;
        let master_out_read = OwnedWinHandle(pty_out_read);
        let pty_out_write = OwnedWinHandle(pty_out_write);

        let mut raw_hpc = HPCON(0);
        let coord = COORD {
            X: cols as i16,
            Y: rows as i16,
        };
        // Pass dwFlags = 0 for maximum compatibility with Windows 10 1809+ inbox ConPTY.
        let hr = unsafe {
            (api.create)(
                coord,
                pty_in_read.raw(),
                pty_out_write.raw(),
                0,
                &mut raw_hpc,
            )
        };
        hr.ok()
            .map_err(|e| anyhow::anyhow!("CreatePseudoConsole failed: {e}"))?;
        let hpcon = OwnedHpcon { hpc: raw_hpc, api };

        // Close ConPTY-side pipe ends in the parent immediately so EOF is delivered cleanly.
        drop(pty_in_read);
        drop(pty_out_write);
        // Rebind master pipe handles after `hpcon` so on any early `?` error path they drop
        // (close) before `hpcon` (`ClosePseudoConsole`), preventing Windows 10 teardown hangs.
        let master_in_write = master_in_write;
        let master_out_read = master_out_read;

        let mut attr_list = ProcThreadAttrList::with_pseudoconsole(hpcon.hpc)?;
        // Only set `STARTF_USESTDHANDLES` (with NULL handles, matching Microsoft Terminal's
        // `ConptyConnection.cpp`) when the parent's own stdio is redirected to a pipe/file
        // (e.g. CI test runners, `> host.log`, or service supervisors). Otherwise, Windows
        // duplicates the parent's redirected pipe handles into the child even when
        // `bInheritHandles = false`, bypassing ConPTY. For normal GUI / interactive console
        // parents, omit `STARTF_USESTDHANDLES` so Win10 inbox ConPTY binds CONIN$/CONOUT$ cleanly.
        let mut startup_info = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOEXW>() as u32,
            ..Default::default()
        };
        if parent_has_redirected_stdio() {
            startup_info.dwFlags = STARTF_USESTDHANDLES;
        }
        let si = STARTUPINFOEXW {
            StartupInfo: startup_info,
            lpAttributeList: attr_list.as_mut_ptr(),
        };

        let program_files = std::env::var("ProgramFiles").ok();
        let system_root = std::env::var("SystemRoot").ok();
        let comspec = std::env::var("ComSpec").ok();
        let candidates = build_windows_shell_candidates(
            program_files.as_deref(),
            system_root.as_deref(),
            comspec.as_deref(),
            |p| Path::new(p).exists(),
        );

        let env_block = build_windows_env_block(
            std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))),
            &[("TERM", "xterm-256color"), ("COLORTERM", "truecolor")],
        );
        let cwd = resolve_windows_cwd();
        let cwd_w: Option<Vec<u16>> = cwd
            .as_ref()
            .map(|p| p.as_os_str().encode_wide().chain(std::iter::once(0)).collect());
        let cwd_pcwstr = cwd_w
            .as_ref()
            .map(|w| PCWSTR(w.as_ptr()))
            .unwrap_or(PCWSTR::null());

        let mut spawned: Option<(OwnedWinHandle, String)> = None;
        let mut last_err: Option<String> = None;
        for cand in candidates {
            let mut cmd_w: Vec<u16> = cand
                .cmdline
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut pi = PROCESS_INFORMATION::default();
            let res = unsafe {
                CreateProcessW(
                    PCWSTR::null(),
                    Some(PWSTR(cmd_w.as_mut_ptr())),
                    None,
                    None,
                    false,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                    Some(env_block.as_ptr().cast()),
                    cwd_pcwstr,
                    &si.StartupInfo,
                    &mut pi,
                )
            };
            match res {
                Ok(()) => {
                    unsafe {
                        let _ = CloseHandle(pi.hThread);
                    }
                    spawned = Some((OwnedWinHandle(pi.hProcess), cand.program));
                    break;
                }
                Err(e) => {
                    warn!(id, shell = %cand.program, error = %e, "failed to launch Windows shell candidate; trying fallback");
                    last_err = Some(format!("CreateProcessW({}) failed: {e}", cand.program));
                }
            }
        }
        drop(attr_list);

        let (child_handle, shell_name) = match spawned {
            Some(pair) => pair,
            None => {
                // Close master_out_read before dropping hpcon so ClosePseudoConsole cannot block.
                drop(master_in_write);
                drop(master_out_read);
                drop(hpcon);
                anyhow::bail!(
                    "{}",
                    last_err.unwrap_or_else(|| "no Windows shell could be launched".to_string())
                );
            }
        };
        info!(id, shell = %shell_name, cols, rows, "spawned Windows ConPTY shell");

        let child = Arc::new(child_handle);
        let hpcon_shared = Arc::new(Mutex::new(Some(hpcon)));
        let closing = Arc::new(AtomicBool::new(false));
        let reader_done = Arc::new((Mutex::new(false), Condvar::new()));
        let exit_code: Arc<Mutex<Option<i32>>> = Arc::new(Mutex::new(None));

        // Dedicated non-blocking writer thread.
        let (input_tx, input_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(PTY_WRITE_QUEUE);
        std::thread::Builder::new()
            .name(format!("relaydesk-pty-in-{id}"))
            .spawn(move || {
                let _guard = master_in_write;
                while let Ok(chunk) = input_rx.recv() {
                    let mut offset = 0usize;
                    while offset < chunk.len() {
                        let mut written: u32 = 0;
                        let res = unsafe {
                            WriteFile(
                                _guard.raw(),
                                Some(&chunk[offset..]),
                                Some(&mut written),
                                None,
                            )
                        };
                        match res {
                            Ok(()) if written > 0 => offset += written as usize,
                            _ => return,
                        }
                    }
                }
            })?;

        // Child-exit watcher thread: on Windows ConPTY, `conhost.exe` renders screen updates
        // asynchronously, and on Windows 10 keeps `h_pty_out` open after the shell exits until
        // `ClosePseudoConsole` is called. Wait briefly for trailing VT output to flush (waking
        // early on EOF or explicit `shutdown()`) before closing the pseudo-console.
        let child_watch = Arc::clone(&child);
        let hpcon_watch = Arc::clone(&hpcon_shared);
        let exit_code_watch = Arc::clone(&exit_code);
        let closing_watch = Arc::clone(&closing);
        let reader_done_watch = Arc::clone(&reader_done);
        std::thread::Builder::new()
            .name(format!("relaydesk-pty-wait-{id}"))
            .spawn(move || {
                unsafe {
                    let _ = WaitForSingleObject(child_watch.raw(), INFINITE);
                    let mut code: u32 = 0;
                    if GetExitCodeProcess(child_watch.raw(), &mut code).is_ok()
                        && let Ok(mut slot) = exit_code_watch.lock()
                    {
                        *slot = Some(code as i32);
                    }
                }
                if !closing_watch.load(Ordering::Acquire)
                    && let Ok(guard) = reader_done_watch.0.lock()
                {
                    let _ = reader_done_watch
                        .1
                        .wait_timeout_while(guard, Duration::from_millis(150), |done| !*done);
                }
                // Drop HPCON outside the mutex; the reader thread actively drains master_out_read
                // so ClosePseudoConsole flushes trailing output and returns cleanly.
                let to_close = hpcon_watch.lock().ok().and_then(|mut slot| slot.take());
                drop(to_close);
            })?;

        // Dedicated output reader thread.
        let closing_reader = Arc::clone(&closing);
        let reader_done_out = Arc::clone(&reader_done);
        let exit_code_reader = Arc::clone(&exit_code);
        let child_reader = Arc::clone(&child);
        std::thread::Builder::new()
            .name(format!("relaydesk-pty-out-{id}"))
            .spawn(move || {
                let _guard = master_out_read;
                let mut buf = [0u8; PTY_READ_CHUNK];
                loop {
                    let mut read_bytes: u32 = 0;
                    let res = unsafe {
                        ReadFile(_guard.raw(), Some(&mut buf), Some(&mut read_bytes), None)
                    };
                    match res {
                        Ok(()) if read_bytes > 0 => {
                            if closing_reader.load(Ordering::Acquire) {
                                // Drain until ERROR_BROKEN_PIPE so ClosePseudoConsole never blocks.
                                continue;
                            }
                            if tx
                                .blocking_send(ControlMsg::TerminalOutput {
                                    id,
                                    data: buf[..read_bytes as usize].to_vec(),
                                })
                                .is_err()
                            {
                                closing_reader.store(true, Ordering::Release);
                            }
                        }
                        Ok(()) => break,
                        Err(_) => break,
                    }
                }
                if let Ok(mut done) = reader_done_out.0.lock() {
                    *done = true;
                    reader_done_out.1.notify_all();
                }
                if !closing_reader.load(Ordering::Acquire) {
                    let mut code = exit_code_reader.lock().ok().and_then(|g| *g);
                    if code.is_none() {
                        // On Windows 11 / fast exits, ConPTY can break the output pipe slightly
                        // before `relaydesk-pty-wait` stores the exit code; wait briefly and query
                        // `GetExitCodeProcess` directly so non-zero exit codes are never lost.
                        unsafe {
                            let _ = WaitForSingleObject(child_reader.raw(), 1000);
                            let mut raw_code: u32 = 0;
                            if GetExitCodeProcess(child_reader.raw(), &mut raw_code).is_ok()
                                && raw_code != STILL_ACTIVE.0 as u32
                            {
                                code = Some(raw_code as i32);
                            }
                        }
                    }
                    let _ = tx.blocking_send(ControlMsg::TerminalClosed {
                        id,
                        exit_code: code.or(Some(0)),
                        error: None,
                    });
                }
            })?;

        Ok(ActivePty {
            hpcon: hpcon_shared,
            input_tx: Some(input_tx),
            child,
            closing,
            reader_done,
        })
    }
}

// ============================================================================
// Unix (Linux / macOS) PTY backend (portable-pty openpty)
// ============================================================================
#[cfg(all(unix, not(any(target_os = "android", target_os = "ios"))))]
mod platform {
    use super::*;
    use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
    use std::io::{Read, Write};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    pub struct ActivePty {
        master: Box<dyn MasterPty + Send>,
        input_tx: Option<SyncSender<Vec<u8>>>,
        child: Arc<Mutex<Box<dyn Child + Send + Sync>>>,
        closing: Arc<AtomicBool>,
    }

    impl ActivePty {
        pub(crate) fn write(&mut self, data: Vec<u8>) -> Result<(), PtyWriteError> {
            let tx = self
                .input_tx
                .as_ref()
                .ok_or_else(|| PtyWriteError::Closed("PTY input writer is closed".into()))?;
            match tx.try_send(data) {
                Ok(()) => Ok(()),
                Err(std::sync::mpsc::TrySendError::Full(_)) => Err(PtyWriteError::Full),
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    Err(PtyWriteError::Closed("PTY input pipe closed".into()))
                }
            }
        }

        #[cfg(test)]
        pub(crate) fn replace_input_tx_for_test(&mut self, tx: SyncSender<Vec<u8>>) {
            self.input_tx = Some(tx);
        }

        pub fn resize(&mut self, cols: u16, rows: u16) -> anyhow::Result<()> {
            self.master.resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
        }

        pub fn shutdown(&mut self) {
            self.closing.store(true, Ordering::Release);
            self.input_tx.take();
            if let Ok(mut child) = self.child.lock() {
                let _ = child.kill();
            }
        }
    }

    fn build_unix_shell_command() -> CommandBuilder {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty() && Path::new(s).exists())
            .or_else(|| {
                Path::new("/bin/bash")
                    .exists()
                    .then(|| "/bin/bash".to_string())
            })
            .unwrap_or_else(|| "/bin/sh".to_string());
        let mut cmd = CommandBuilder::new(shell);
        if let Ok(home) = std::env::var("HOME") {
            let p = PathBuf::from(home);
            if p.is_dir() {
                cmd.cwd(p);
            }
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd
    }

    pub fn spawn_platform_pty(
        id: u32,
        cols: u16,
        rows: u16,
        tx: mpsc::Sender<ControlMsg>,
    ) -> anyhow::Result<ActivePty> {
        let pty_system = native_pty_system();
        let pair = pty_system.openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;

        let cmd = build_unix_shell_command();
        let child = Arc::new(Mutex::new(pair.slave.spawn_command(cmd)?));
        // Drop slave side in parent so reader gets EOF immediately when shell exits.
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader()?;
        let mut writer = pair.master.take_writer()?;
        let closing = Arc::new(AtomicBool::new(false));

        let (input_tx, input_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(PTY_WRITE_QUEUE);
        std::thread::Builder::new()
            .name(format!("relaydesk-pty-in-{id}"))
            .spawn(move || {
                while let Ok(chunk) = input_rx.recv() {
                    if writer.write_all(&chunk).and_then(|()| writer.flush()).is_err() {
                        break;
                    }
                }
            })?;

        let closing_reader = Arc::clone(&closing);
        let child_reader = Arc::clone(&child);
        std::thread::Builder::new()
            .name(format!("relaydesk-pty-out-{id}"))
            .spawn(move || {
                let mut buf = [0u8; PTY_READ_CHUNK];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if closing_reader.load(Ordering::Acquire) {
                                break;
                            }
                            if tx
                                .blocking_send(ControlMsg::TerminalOutput {
                                    id,
                                    data: buf[..n].to_vec(),
                                })
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                if !closing_reader.load(Ordering::Acquire) {
                    let exit_code = child_reader
                        .lock()
                        .ok()
                        .and_then(|mut c| c.wait().ok())
                        .map(|st| st.exit_code() as i32)
                        .or(Some(0));
                    let _ = tx.blocking_send(ControlMsg::TerminalClosed {
                        id,
                        exit_code,
                        error: None,
                    });
                }
            })?;

        Ok(ActivePty {
            master: pair.master,
            input_tx: Some(input_tx),
            child,
            closing,
        })
    }
}

#[cfg(any(target_os = "android", target_os = "ios"))]
mod platform {
    use super::*;

    pub(super) struct ActivePty;

    impl ActivePty {
        pub(super) fn write(&self, _data: Vec<u8>) -> Result<(), PtyWriteError> {
            Err(PtyWriteError::Closed(
                "host PTY is not supported on mobile".into(),
            ))
        }

        pub(super) fn resize(&self, _cols: u16, _rows: u16) -> anyhow::Result<()> {
            Ok(())
        }

        pub(super) fn shutdown(&mut self) {}
    }

    pub(super) fn spawn_platform_pty(
        _id: u32,
        _cols: u16,
        _rows: u16,
        _tx: mpsc::Sender<ControlMsg>,
    ) -> anyhow::Result<ActivePty> {
        anyhow::bail!("host PTY is not supported on mobile (viewer-only)")
    }
}

use platform::{ActivePty, spawn_platform_pty};

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn pty_executes_command_and_streams_output() {
        let (tx, mut rx) = mpsc::channel(64);
        let mut mgr = HostTerminalManager::new(tx);
        mgr.open(1, 80, 24);
        let nl = if cfg!(target_os = "windows") { "\r\n" } else { "\n" };
        mgr.write(1, format!("echo RELAYDESK_PTY_OK{nl}").as_bytes());

        let mut collected = Vec::new();
        let mut sent_exit = false;
        let mut closed_code = None;
        let timeout_secs = if cfg!(target_os = "windows") { 25 } else { 5 };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
        while closed_code.is_none() {
            let msg = tokio::time::timeout_at(deadline, rx.recv())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "timed out waiting for PTY output (sent_exit={sent_exit}), got: {:?}",
                        String::from_utf8_lossy(&collected)
                    )
                })
                .expect("PTY channel closed");
            match msg {
                ControlMsg::TerminalOutput { id: 1, data } => {
                    collected.extend_from_slice(&data);
                    if !sent_exit
                        && String::from_utf8_lossy(&collected).contains("RELAYDESK_PTY_OK")
                    {
                        sent_exit = true;
                        mgr.write(1, format!("exit 0{nl}").as_bytes());
                    }
                }
                ControlMsg::TerminalClosed {
                    id: 1, exit_code, ..
                } => closed_code = Some(exit_code),
                _ => {}
            }
        }
        let text = String::from_utf8_lossy(&collected);
        assert!(
            text.contains("RELAYDESK_PTY_OK"),
            "expected marker in PTY output, got: {text:?} (exit_code={closed_code:?})"
        );
        assert_eq!(closed_code, Some(Some(0)));
    }

    #[tokio::test]
    async fn pty_reports_nonzero_exit_code_and_supports_resize_and_utf8() {
        let (tx, mut rx) = mpsc::channel(64);
        let mut mgr = HostTerminalManager::new(tx);
        mgr.open(2, 80, 24);
        mgr.resize(2, 120, 32);
        let nl = if cfg!(target_os = "windows") { "\r\n" } else { "\n" };
        mgr.write(2, format!("echo UTF8_中文_OK{nl}").as_bytes());

        let mut collected = Vec::new();
        let mut sent_exit = false;
        let mut closed_code = None;
        let timeout_secs = if cfg!(target_os = "windows") { 25 } else { 5 };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
        while closed_code.is_none() {
            let msg = tokio::time::timeout_at(deadline, rx.recv())
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "timed out waiting for PTY output (sent_exit={sent_exit}), got: {:?}",
                        String::from_utf8_lossy(&collected)
                    )
                })
                .expect("PTY channel closed");
            match msg {
                ControlMsg::TerminalOutput { id: 2, data } => {
                    collected.extend_from_slice(&data);
                    if !sent_exit && String::from_utf8_lossy(&collected).contains("UTF8_中文_OK") {
                        sent_exit = true;
                        mgr.write(2, format!("exit 42{nl}").as_bytes());
                    }
                }
                ControlMsg::TerminalClosed {
                    id: 2, exit_code, ..
                } => closed_code = Some(exit_code),
                _ => {}
            }
        }
        let text = String::from_utf8_lossy(&collected);
        assert!(
            text.contains("UTF8_中文_OK"),
            "expected UTF-8 marker in PTY output, got: {text:?} (exit_code={closed_code:?})"
        );
        assert_eq!(closed_code, Some(Some(42)));
    }

    #[tokio::test]
    async fn pty_close_does_not_deadlock_or_emit_spurious_closed() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut mgr = HostTerminalManager::new(tx);
        mgr.open(3, 80, 24);
        mgr.close(3);

        // Dropping manager after closing should return immediately with no hang.
        drop(mgr);
        while let Ok(msg) = rx.try_recv() {
            assert!(
                !matches!(msg, ControlMsg::TerminalClosed { id: 3, .. }),
                "explicit close should not emit spurious TerminalClosed"
            );
        }
    }

    #[test]
    fn windows_shell_candidates_prefer_pwsh_then_powershell_then_cmd_with_utf8() {
        let cands = build_windows_shell_candidates(
            Some(r"C:\Program Files"),
            Some(r"C:\Windows"),
            Some(r"C:\Windows\system32\cmd.exe"),
            |p| {
                p.eq_ignore_ascii_case(r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe")
                    || p.eq_ignore_ascii_case(r"C:\Windows\system32\cmd.exe")
            },
        );
        assert_eq!(cands.len(), 2);
        assert_eq!(
            cands[0].program,
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"
        );
        assert!(cands[0].cmdline.contains("-NoLogo -NoExit -Command"));
        assert!(cands[0].cmdline.contains("chcp.com 65001"));
        assert!(cands[0].cmdline.contains("UTF8Encoding"));
        assert_eq!(cands[1].program, r"C:\Windows\system32\cmd.exe");
        assert!(cands[1].cmdline.ends_with("/K chcp 65001 >NUL"));

        // When PowerShell 7 exists in a path with spaces, executable is properly quoted.
        let with_pwsh = build_windows_shell_candidates(
            Some(r"C:\Program Files"),
            Some(r"C:\Windows"),
            None,
            |p| p.eq_ignore_ascii_case(r"C:\Program Files\PowerShell\7\pwsh.exe"),
        );
        assert_eq!(with_pwsh.len(), 1);
        assert!(
            with_pwsh[0]
                .cmdline
                .starts_with(r#""C:\Program Files\PowerShell\7\pwsh.exe" -NoLogo"#)
        );
    }

    #[test]
    fn windows_env_block_is_sorted_case_insensitively_and_double_nul_terminated() {
        let block = build_windows_env_block(
            [
                ("Path", r"C:\Windows\System32"),
                ("ComSpec", r"C:\Windows\system32\cmd.exe"),
                ("term", "dumb"),
            ],
            &[("TERM", "xterm-256color"), ("COLORTERM", "truecolor")],
        );
        assert!(block.ends_with(&[0, 0]));
        let entries: Vec<String> = block[..block.len() - 2]
            .split(|&u| u == 0)
            .map(String::from_utf16_lossy)
            .collect();
        assert_eq!(
            entries,
            vec![
                "COLORTERM=truecolor",
                r"ComSpec=C:\Windows\system32\cmd.exe",
                r"Path=C:\Windows\System32",
                "TERM=xterm-256color",
            ]
        );
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[tokio::test]
    async fn pty_full_queue_keeps_shell_alive_and_disconnected_pipe_emits_closed() {
        let (tx, mut rx) = mpsc::channel(16);
        let mut mgr = HostTerminalManager::new(tx);
        mgr.open(7, 80, 24);
        assert!(mgr.sessions.contains_key(&7));

        // 1. A full input queue must NOT kill the shell or emit a spurious close.
        let (full_tx, _hold_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(1);
        full_tx.send(b"fill".to_vec()).unwrap();
        mgr.sessions.get_mut(&7).unwrap().replace_input_tx_for_test(full_tx);
        mgr.write(7, b"overflow");
        assert!(mgr.sessions.contains_key(&7), "full queue must not close live PTY");
        while let Ok(msg) = rx.try_recv() {
            assert!(!matches!(msg, ControlMsg::TerminalClosed { id: 7, .. }));
        }

        // 2. A disconnected input pipe closes the PTY and explicitly notifies TerminalClosed.
        let (dead_tx, dead_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(1);
        drop(dead_rx);
        mgr.sessions.get_mut(&7).unwrap().replace_input_tx_for_test(dead_tx);
        mgr.write(7, b"after-disconnect");
        assert!(!mgr.sessions.contains_key(&7));
        let mut saw_closed = false;
        while let Ok(msg) = rx.try_recv() {
            if matches!(msg, ControlMsg::TerminalClosed { id: 7, error: Some(_), .. }) {
                saw_closed = true;
            }
        }
        assert!(saw_closed, "forced PTY close must emit TerminalClosed");
    }
}
