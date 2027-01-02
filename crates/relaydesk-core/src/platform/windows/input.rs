use super::*;

const XBUTTON1_DATA: u32 = 0x0001;
const XBUTTON2_DATA: u32 = 0x0002;
const WHEEL_DELTA: f32 = 120.0;

/// Returns `true` when the current process runs under `NT AUTHORITY\SYSTEM`
fn is_running_as_local_system() -> bool {
    static IS_SYSTEM: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *IS_SYSTEM.get_or_init(|| unsafe {
        let mut sid_buf = [0u8; 68]; // SECURITY_MAX_SID_SIZE
        let mut sid_len = sid_buf.len() as u32;
        let psid = PSID(sid_buf.as_mut_ptr() as *mut std::ffi::c_void);
        if CreateWellKnownSid(WinLocalSystemSid, None, Some(psid), &mut sid_len).is_err() {
            return false;
        }
        let mut is_member = BOOL(0);
        CheckTokenMembership(None, psid, &mut is_member).is_ok() && is_member.as_bool()
    })
}

/// Resolve `(vk, hardware_scancode, is_extended)` for Windows `SendInput`.
/// Uses the active foreground thread's keyboard layout with `MAPVK_VK_TO_VSC_EX`
/// and falls back to the deterministic IBM Set-1 hardware scan code table so
/// left/right modifiers (`VK_LCONTROL`, `VK_LMENU`, `VK_LWIN`) never get scan code `0`
/// and `PrintScreen` (`VK_SNAPSHOT`) always uses `0x37` (`E0 37`) rather than `0x54` (SysRq).
fn resolve_vk_and_scan(code: UnifiedKeyCode) -> (u16, u16, bool) {
    let (vk, mut is_extended) = code.to_windows_vk();
    let fallback_scan = code.to_windows_scancode();
    if code == UnifiedKeyCode::PrintScreen {
        return (vk, fallback_scan, true);
    }

    let raw = unsafe {
        let fg = GetForegroundWindow();
        let tid = if !fg.is_invalid() {
            GetWindowThreadProcessId(fg, None)
        } else {
            0
        };
        let hkl = GetKeyboardLayout(tid);
        let hkl_opt = (!hkl.is_invalid()).then_some(hkl);
        let mapped = MapVirtualKeyExW(vk as u32, MAPVK_VK_TO_VSC_EX, hkl_opt);
        if mapped != 0 {
            mapped
        } else {
            MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC)
        }
    };

    let prefix = raw >> 8;
    if prefix == 0xE0 || prefix == 0xE1 {
        is_extended = true;
    }
    let low = (raw & 0xFF) as u16;
    let scan = if low != 0 { low } else { fallback_scan };
    (vk, scan, is_extended)
}

/// True for numpad digit/decimal keys whose physical meaning depends on the remote Host's live
/// NumLock state. Injecting them as hardware Set-1 scan codes (`KEYEVENTF_SCANCODE`, `wVk = 0`)
/// lets Windows `win32k` translate them to digits when NumLock is ON or navigation keys when OFF.
const fn uses_hardware_scancode_only(code: UnifiedKeyCode) -> bool {
    use UnifiedKeyCode::*;
    matches!(
        code,
        Numpad0
            | Numpad1
            | Numpad2
            | Numpad3
            | Numpad4
            | Numpad5
            | Numpad6
            | Numpad7
            | Numpad8
            | Numpad9
            | NumpadDecimal
    )
}

fn make_keyboard_input_for_code(code: UnifiedKeyCode, down: bool) -> INPUT {
    if uses_hardware_scancode_only(code) {
        let mut flags = KEYEVENTF_SCANCODE;
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        return INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: code.to_windows_scancode(),
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
    }
    let (vk, scan, is_ext) = resolve_vk_and_scan(code);
    make_keyboard_input(vk, scan, is_ext, down)
}

fn make_keyboard_input(vk: u16, scan: u16, is_extended: bool, down: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if is_extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn send_input_batch(inputs: &[INPUT]) -> Result<()> {
    if inputs.is_empty() {
        return Ok(());
    }
    let _ = sync_thread_to_input_desktop();
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent == 0 {
        let err = unsafe { GetLastError().0 };
        let secure_desk = is_input_desktop_inaccessible();
        warn!(
            win32_err = err,
            secure_desk,
            count = inputs.len(),
            "SendInput returned 0 (blocked by UIPI or secure desktop restriction)"
        );
        if secure_desk {
            anyhow::bail!(
                "被控端处于锁屏或 UAC 安全桌面，普通权限无法注入键鼠；请在 Win10 被控端「设置 → 安装系统服务」后即可直接控制和解锁锁屏"
            );
        }
        anyhow::bail!(
            "被控端 Windows 拦截了键鼠输入（当前可能聚焦在管理员权限窗口或安全桌面；建议在被控端安装 RelayDesk 系统服务或以管理员身份运行）"
        );
    }
    if (sent as usize) < inputs.len() {
        warn!(
            sent,
            expected = inputs.len(),
            "SendInput injected fewer input events than requested"
        );
    }
    Ok(())
}

/// Atomically release any unrelated stuck modifier keys and press+release `keys` in a single
/// `SendInput` batch so Windows never interleaves events or traps a stuck Win/Alt/Ctrl modifier.
fn send_key_chord_atomic(keys: &[UnifiedKeyCode]) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut batch: Vec<INPUT> = Vec::with_capacity(keys.len() * 2 + 8);
    for (vk, scan, is_ext) in stale_modifier_vks_for_chord(keys) {
        let held = unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 };
        if held {
            batch.push(make_keyboard_input(vk, scan, is_ext, false));
        }
    }
    for &code in keys {
        batch.push(make_keyboard_input_for_code(code, true));
    }
    for &code in keys.iter().rev() {
        batch.push(make_keyboard_input_for_code(code, false));
    }
    send_input_batch(&batch)
}

/// Invoke `ShellExecuteW("open", file, params)` on a short-lived STA COM thread so it works
/// reliably from Tokio worker threads without conflicting with MTA COM initialization.
fn shell_execute_in_sta(file: &str, params: Option<&str>) -> Result<()> {
    let file_owned = file.to_string();
    let params_owned = params.map(str::to_string);
    let handle = std::thread::spawn(move || unsafe {
        let com_hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let file_w: Vec<u16> = file_owned.encode_utf16().chain(std::iter::once(0)).collect();
        let params_w: Option<Vec<u16>> = params_owned
            .as_deref()
            .map(|p| p.encode_utf16().chain(std::iter::once(0)).collect());
        let params_ptr = params_w
            .as_ref()
            .map(|v| PCWSTR(v.as_ptr()))
            .unwrap_or(PCWSTR::null());
        let res = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(file_w.as_ptr()),
            params_ptr,
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        if com_hr.is_ok() {
            CoUninitialize();
        }
        let code = res.0 as isize;
        if code <= 32 {
            anyhow::bail!("ShellExecuteW({file_owned}) failed with code {code}");
        }
        Ok(())
    });
    handle
        .join()
        .map_err(|_| anyhow::anyhow!("ShellExecuteW helper thread panicked"))?
}

/// Spawn an interactive shell command under the currently logged-in console user's token.
/// Required when the host worker runs as `LocalSystem` (`RelayDeskService`) so Explorer /
/// LockWorkStation / TaskMgr execute inside the logged-in user's desktop profile.
fn spawn_in_active_user_session(cmd_line: &str, hidden: bool) -> Result<()> {
    let sid = unsafe { WTSGetActiveConsoleSessionId() };
    if sid == u32::MAX {
        anyhow::bail!("no active interactive Windows console session");
    }
    unsafe {
        let mut raw_token = HANDLE::default();
        WTSQueryUserToken(sid, &mut raw_token)
            .context("WTSQueryUserToken failed (no logged-in interactive user)")?;

        let mut primary_token = HANDLE::default();
        let dup_res = DuplicateTokenEx(
            raw_token,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary_token,
        );
        let _ = CloseHandle(raw_token);
        dup_res.context("DuplicateTokenEx failed")?;

        let mut env_block: *mut std::ffi::c_void = std::ptr::null_mut();
        let has_env = CreateEnvironmentBlock(&mut env_block, Some(primary_token), false).is_ok()
            && !env_block.is_null();

        let mut cmd_w: Vec<u16> = cmd_line.encode_utf16().chain(std::iter::once(0)).collect();
        let mut desktop_w: Vec<u16> = "winsta0\\default"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let si = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop_w.as_mut_ptr()),
            dwFlags: STARTF_USESHOWWINDOW,
            wShowWindow: if hidden { 0 } else { SW_SHOWNORMAL.0 as u16 },
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        let mut flags = if hidden {
            CREATE_NO_WINDOW
        } else {
            NORMAL_PRIORITY_CLASS
        };
        if has_env {
            flags |= CREATE_UNICODE_ENVIRONMENT;
        }
        let env_ptr = has_env.then_some(env_block as *const std::ffi::c_void);

        let launch_res = CreateProcessAsUserW(
            Some(primary_token),
            PCWSTR::null(),
            Some(PWSTR(cmd_w.as_mut_ptr())),
            None,
            None,
            false,
            flags,
            env_ptr,
            PCWSTR::null(),
            &si,
            &mut pi,
        );

        if has_env {
            let _ = DestroyEnvironmentBlock(env_block as *const std::ffi::c_void);
        }
        let _ = CloseHandle(primary_token);
        launch_res.with_context(|| format!("CreateProcessAsUserW({cmd_line}) failed"))?;
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
    }
    Ok(())
}

fn windows_system_exe(rel_path: &str) -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
    format!("{}\\{rel_path}", root.trim_end_matches('\\'))
}

fn launch_user_shell_action(exe_rel_path: &str, args: Option<&str>, hidden: bool) -> Result<()> {
    let exe_full = windows_system_exe(exe_rel_path);
    if is_running_as_local_system() {
        let cmd = match args {
            Some(a) if !a.is_empty() => format!("\"{exe_full}\" {a}"),
            _ => format!("\"{exe_full}\""),
        };
        spawn_in_active_user_session(&cmd, hidden)
    } else {
        shell_execute_in_sta(&exe_full, args)
    }
}

fn lock_windows_workstation() -> Result<()> {
    if is_running_as_local_system() {
        let rundll = windows_system_exe(r"System32\rundll32.exe");
        let cmd = format!("\"{rundll}\" user32.dll,LockWorkStation");
        if spawn_in_active_user_session(&cmd, true).is_ok() {
            return Ok(());
        }
    }
    unsafe { LockWorkStation() }.context("LockWorkStation failed")
}

fn trigger_start_menu_shell_fallback() -> Result<()> {
    unsafe {
        let hwnd = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null())
            .context("FindWindowW(Shell_TrayWnd) failed")?;
        PostMessageW(
            Some(hwnd),
            WM_SYSCOMMAND,
            WPARAM(SC_TASKLIST as usize),
            LPARAM(0),
        )
        .context("PostMessageW(SC_TASKLIST) failed")
    }
}

enum WinInputTask {
    MouseMove {
        x_norm: f32,
        y_norm: f32,
        mon: MonitorRect,
    },
    MouseRaw {
        flags: MOUSE_EVENT_FLAGS,
        dx: i32,
        dy: i32,
        mouse_data: u32,
    },
    KeyEvent {
        code: UnifiedKeyCode,
        down: bool,
    },
    KeyChord {
        keys: Vec<UnifiedKeyCode>,
    },
    TextInput {
        text: String,
    },
}

/// Dedicated windowless Win32 OS thread for `SetThreadDesktop` + `SendInput`.
/// Running on a pure OS thread (never a Tokio worker thread that might own COM or a hidden
/// message queue) ensures `SetThreadDesktop(Winlogon)` always succeeds when running as
/// `RelayDeskService` (`LocalSystem`), enabling live mouse/keyboard control on Win10 lock screen
/// and UAC prompts.
struct DedicatedWinInputWorker {
    tx: std::sync::mpsc::SyncSender<(WinInputTask, std::sync::mpsc::SyncSender<Result<()>>)>,
}

impl DedicatedWinInputWorker {
    fn spawn() -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(
            WinInputTask,
            std::sync::mpsc::SyncSender<Result<()>>,
        )>(64);
        let _ = std::thread::Builder::new()
            .name("relaydesk-win-input".into())
            .spawn(move || {
                enable_per_monitor_dpi_awareness();
                let _ = sync_thread_to_input_desktop();
                while let Ok((task, reply)) = rx.recv() {
                    let res = execute_win_input_task(task);
                    let _ = reply.send(res);
                }
            });
        Self { tx }
    }

    fn exec(&self, task: WinInputTask) -> Result<()> {
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        self.tx
            .send((task, reply_tx))
            .map_err(|_| anyhow::anyhow!("Windows input worker stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("Windows input worker dropped reply"))?
    }
}

fn execute_win_input_task(task: WinInputTask) -> Result<()> {
    // Always sync this pure windowless thread to the active input desktop (`Default` or `Winlogon`)
    // BEFORE querying virtual screen metrics or calling `SendInput`.
    let _ = sync_thread_to_input_desktop();
    match task {
        WinInputTask::MouseMove {
            x_norm,
            y_norm,
            mon,
        } => {
            let (vx, vy, vw, vh) = unsafe {
                (
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                    GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    GetSystemMetrics(SM_CYVIRTUALSCREEN),
                )
            };
            let (flags, dx, dy) = if vw > 0 && vh > 0 {
                let virtual_desk = MonitorRect {
                    left: vx,
                    top: vy,
                    right: vx + vw,
                    bottom: vy + vh,
                };
                let (dx, dy) = monitor_norm_to_virtual_abs(x_norm, y_norm, mon, virtual_desk);
                (
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    dx,
                    dy,
                )
            } else {
                (
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                    norm_to_win32_abs(x_norm),
                    norm_to_win32_abs(y_norm),
                )
            };
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dy,
                        mouseData: 0,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            send_input_batch(&[input])
        }
        WinInputTask::MouseRaw {
            flags,
            dx,
            dy,
            mouse_data,
        } => {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dy,
                        mouseData: mouse_data,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            send_input_batch(&[input])
        }
        WinInputTask::KeyEvent { code, down } => {
            send_input_batch(&[make_keyboard_input_for_code(code, down)])
        }
        WinInputTask::KeyChord { keys } => send_key_chord_atomic(&keys),
        WinInputTask::TextInput { text } => {
            let mut batch: Vec<INPUT> = Vec::with_capacity(text.len() * 2);
            for unit in text.encode_utf16() {
                batch.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: unit,
                            dwFlags: KEYEVENTF_UNICODE,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
                batch.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: unit,
                            dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
            }
            send_input_batch(&batch)
        }
    }
}

/// Windows input injector backed by Win32 `SendInput` on a dedicated windowless OS thread,
/// with multi-monitor virtual desktop coordinate mapping, automatic secure-desktop switching
/// (`Winlogon` / UAC), native OS shortcut handling (`LockWorkStation`, Explorer Shell CLSIDs,
/// `taskmgr.exe`), and `SendSAS`.
pub struct WindowsInputInjector {
    active_monitor: ActiveMonitorShared,
    held_mods: HeldWindowsModifiers,
    worker: DedicatedWinInputWorker,
}

impl WindowsInputInjector {
    pub fn new() -> Self {
        Self::with_shared_monitor(Arc::new(Mutex::new(MonitorRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        })))
    }

    pub(super) fn with_shared_monitor(active_monitor: ActiveMonitorShared) -> Self {
        Self {
            active_monitor,
            held_mods: HeldWindowsModifiers::default(),
            worker: DedicatedWinInputWorker::spawn(),
        }
    }

    fn send_mouse(&self, flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, mouse_data: u32) -> Result<()> {
        self.worker.exec(WinInputTask::MouseRaw {
            flags,
            dx,
            dy,
            mouse_data,
        })
    }
}

impl Default for WindowsInputInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl InputInjector for WindowsInputInjector {
    fn mouse_move(&mut self, x_norm: f32, y_norm: f32) -> Result<()> {
        let mon = self
            .active_monitor
            .lock()
            .map(|g| *g)
            .unwrap_or(MonitorRect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            });
        self.worker.exec(WinInputTask::MouseMove {
            x_norm,
            y_norm,
            mon,
        })
    }

    fn mouse_button(&mut self, button: MouseButton, down: bool) -> Result<()> {
        let (flags, data) = match (button, down) {
            (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, XBUTTON1_DATA),
            (MouseButton::Back, false) => (MOUSEEVENTF_XUP, XBUTTON1_DATA),
            (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, XBUTTON2_DATA),
            (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, XBUTTON2_DATA),
        };
        self.send_mouse(flags, 0, 0, data)
    }

    fn mouse_wheel(&mut self, dx: f32, dy: f32) -> Result<()> {
        if dy.abs() > f32::EPSILON {
            let delta = (dy * WHEEL_DELTA).round() as i32;
            self.send_mouse(MOUSEEVENTF_WHEEL, 0, 0, delta as u32)?;
        }
        if dx.abs() > f32::EPSILON {
            let delta = (dx * WHEEL_DELTA).round() as i32;
            self.send_mouse(MOUSEEVENTF_HWHEEL, 0, 0, delta as u32)?;
        }
        Ok(())
    }

    fn key_event(&mut self, code: UnifiedKeyCode, down: bool) -> Result<()> {
        let is_system = is_running_as_local_system();
        if let Some((shortcut, to_release)) = self.held_mods.on_key_event(code, down, is_system) {
            for m in to_release {
                let _ = self.worker.exec(WinInputTask::KeyEvent {
                    code: m,
                    down: false,
                });
            }
            return match shortcut {
                WindowsSystemShortcut::LockScreen => lock_windows_workstation(),
                WindowsSystemShortcut::SwitchWindows => launch_user_shell_action(
                    "explorer.exe",
                    Some("shell:::{3080F90E-D7AD-11D9-BD98-0000947B0257}"),
                    false,
                ),
                WindowsSystemShortcut::TaskManager => {
                    launch_user_shell_action(r"System32\taskmgr.exe", None, false)
                }
                _ => Ok(()),
            };
        }

        self.worker.exec(WinInputTask::KeyEvent { code, down })
    }

    fn send_key_combo(&mut self, keys: &[UnifiedKeyCode]) -> Result<()> {
        self.held_mods.clear();

        match classify_windows_shortcut(keys) {
            Some(WindowsSystemShortcut::LockScreen) => {
                info!("executing Windows LockScreen shortcut via LockWorkStation");
                lock_windows_workstation()
            }
            Some(WindowsSystemShortcut::SwitchWindows) => {
                // Windows 10 blocks SendInput(Alt+Tab) for all non-UIAccess processes; invoke
                // the official Task View / Window Switcher shell namespace CLSID instead.
                info!("executing Windows SwitchWindows shortcut via Task View shell CLSID");
                launch_user_shell_action(
                    "explorer.exe",
                    Some("shell:::{3080F90E-D7AD-11D9-BD98-0000947B0257}"),
                    false,
                )
                .or_else(|e| {
                    warn!(error = %e, "Task View shell launch failed; falling back to SendInput");
                    self.worker.exec(WinInputTask::KeyChord {
                        keys: keys.to_vec(),
                    })
                })
            }
            Some(WindowsSystemShortcut::ShowDesktop) => {
                // Shell ToggleDesktop CLSID works even when an elevated window has focus (UIPI).
                info!("executing Windows ShowDesktop shortcut via shell CLSID");
                launch_user_shell_action(
                    "explorer.exe",
                    Some("shell:::{3080F90D-D7AD-11D9-BD98-0000947B0257}"),
                    false,
                )
                .or_else(|e| {
                    warn!(error = %e, "Show Desktop shell launch failed; falling back to SendInput");
                    self.worker.exec(WinInputTask::KeyChord {
                        keys: keys.to_vec(),
                    })
                })
            }
            Some(WindowsSystemShortcut::FileExplorer) => {
                info!("executing Windows FileExplorer shortcut via explorer.exe");
                launch_user_shell_action("explorer.exe", None, false).or_else(|e| {
                    warn!(error = %e, "explorer.exe launch failed; falling back to SendInput");
                    self.worker.exec(WinInputTask::KeyChord {
                        keys: keys.to_vec(),
                    })
                })
            }
            Some(WindowsSystemShortcut::RunDialog) => {
                info!("executing Windows RunDialog shortcut via shell CLSID");
                launch_user_shell_action(
                    "explorer.exe",
                    Some("shell:::{2559a1f3-21d7-11d4-bdaf-00c04f60b9f0}"),
                    false,
                )
                .or_else(|e| {
                    warn!(error = %e, "Run dialog shell launch failed; falling back to SendInput");
                    self.worker.exec(WinInputTask::KeyChord {
                        keys: keys.to_vec(),
                    })
                })
            }
            Some(WindowsSystemShortcut::TaskManager) => {
                // Non-elevated SendInput(Ctrl+Shift+Esc) is ignored on Windows 10; launch
                // taskmgr.exe directly in standard user sessions, or use atomic SendInput
                // when running as LocalSystem.
                info!("executing Windows TaskManager shortcut");
                if is_running_as_local_system() {
                    self.worker
                        .exec(WinInputTask::KeyChord {
                            keys: keys.to_vec(),
                        })
                        .or_else(|e| {
                            warn!(error = %e, "SYSTEM SendInput(Ctrl+Shift+Esc) failed; launching taskmgr.exe");
                            launch_user_shell_action(r"System32\taskmgr.exe", None, false)
                        })
                } else {
                    launch_user_shell_action(r"System32\taskmgr.exe", None, false).or_else(|e| {
                        warn!(error = %e, "taskmgr.exe launch failed; falling back to SendInput");
                        self.worker.exec(WinInputTask::KeyChord {
                            keys: keys.to_vec(),
                        })
                    })
                }
            }
            Some(WindowsSystemShortcut::StartMenu) => {
                info!("executing Windows StartMenu shortcut");
                self.worker
                    .exec(WinInputTask::KeyChord {
                        keys: keys.to_vec(),
                    })
                    .or_else(|e| {
                        warn!(error = %e, "SendInput(Win) blocked; trying Shell_TrayWnd SC_TASKLIST fallback");
                        trigger_start_menu_shell_fallback().map_err(|_| e)
                    })
            }
            Some(WindowsSystemShortcut::PrintScreen) | None => {
                self.worker.exec(WinInputTask::KeyChord {
                    keys: keys.to_vec(),
                })
            }
        }
    }

    fn text_input(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.worker.exec(WinInputTask::TextInput {
            text: text.to_string(),
        })
    }

    fn send_ctrl_alt_del(&mut self) -> Result<()> {
        // Prefer asking the Session-0 LocalSystem service to call SendSAS(FALSE);
        // fall back to calling locally only when this process itself runs as LocalSystem.
        if windows_service::request_service_send_sas().is_ok() {
            return Ok(());
        }
        if is_running_as_local_system() {
            return invoke_send_sas_local();
        }
        anyhow::bail!(
            "Ctrl+Alt+Del 需要被控端安装并运行 RelayDesk Windows 服务（请在被控端「设置」中一键安装服务）"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numpad_digits_and_decimal_use_scancode_only_while_other_keys_keep_vk() {
        for (code, expected_scan) in [
            (UnifiedKeyCode::Numpad4, 0x4B),
            (UnifiedKeyCode::NumpadDecimal, 0x53),
        ] {
            let down = make_keyboard_input_for_code(code, true);
            let up = make_keyboard_input_for_code(code, false);
            let ki_d = unsafe { down.Anonymous.ki };
            let ki_u = unsafe { up.Anonymous.ki };
            assert_eq!(ki_d.wVk.0, 0);
            assert_eq!(ki_d.wScan, expected_scan);
            assert!(ki_d.dwFlags.contains(KEYEVENTF_SCANCODE));
            assert!(!ki_d.dwFlags.contains(KEYEVENTF_KEYUP));
            assert_eq!(ki_u.wVk.0, 0);
            assert_eq!(ki_u.wScan, expected_scan);
            assert!(ki_u.dwFlags.contains(KEYEVENTF_SCANCODE));
            assert!(ki_u.dwFlags.contains(KEYEVENTF_KEYUP));
        }

        for code in [
            UnifiedKeyCode::KeyA,
            UnifiedKeyCode::PrintScreen,
            UnifiedKeyCode::NumpadEnter,
            UnifiedKeyCode::MetaLeft,
        ] {
            let down = make_keyboard_input_for_code(code, true);
            let ki = unsafe { down.Anonymous.ki };
            assert_ne!(ki.wVk.0, 0, "expected VK for {code:?}");
            assert!(!ki.dwFlags.contains(KEYEVENTF_SCANCODE), "unexpected KEYEVENTF_SCANCODE for {code:?}");
        }
    }
}
