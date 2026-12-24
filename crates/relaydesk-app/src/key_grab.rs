use relaydesk_core::viewer::ViewerHandle;
use relaydesk_proto::{ControlMsg, UnifiedKeyCode};

/// Send an ordered key combination (e.g. `[MetaLeft, KeyD]` or `[AltLeft, Tab]`):
/// presses every key in order, then releases them in reverse order.
pub fn send_shortcut(handle: &ViewerHandle, keys: &[UnifiedKeyCode]) {
    for &code in keys {
        handle.send_control(ControlMsg::KeyEvent { code, down: true });
    }
    for &code in keys.iter().rev() {
        handle.send_control(ControlMsg::KeyEvent { code, down: false });
    }
}

/// Map Windows virtual-key codes that belong to OS-level system shortcuts to `UnifiedKeyCode`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const fn vk_to_system_unified_key(vk: u32) -> Option<UnifiedKeyCode> {
    match vk {
        0x5B => Some(UnifiedKeyCode::MetaLeft),     // VK_LWIN
        0x5C => Some(UnifiedKeyCode::MetaRight),    // VK_RWIN
        0x09 => Some(UnifiedKeyCode::Tab),          // VK_TAB
        0x1B => Some(UnifiedKeyCode::Escape),       // VK_ESCAPE
        0x2C => Some(UnifiedKeyCode::PrintScreen),  // VK_SNAPSHOT
        0x5D => Some(UnifiedKeyCode::ContextMenu),  // VK_APPS
        _ => None,
    }
}

/// Decides whether an intercepted Windows low-level key event should be swallowed locally
/// and forwarded to the active remote desktop session instead.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const fn should_grab_windows_key(vk: u32, alt_down: bool, ctrl_down: bool) -> bool {
    match vk {
        // Windows keys (Start menu & Win+* combinations)
        0x5B | 0x5C => true,
        // Alt+Tab / Alt+Shift+Tab
        0x09 => alt_down,
        // Alt+Esc / Ctrl+Esc / Ctrl+Shift+Esc
        0x1B => alt_down || ctrl_down,
        // PrintScreen
        0x2C => true,
        _ => false,
    }
}

/// Returns `true` on platforms where OS-level system key grabbing (`Win` / `Alt+Tab`) is supported.
pub const fn supports_os_key_grab() -> bool {
    cfg!(target_os = "windows")
}

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use std::sync::{Mutex, OnceLock};

    const WH_KEYBOARD_LL: i32 = 13;
    const WM_KEYDOWN: usize = 0x0100;
    const WM_KEYUP: usize = 0x0101;
    const WM_SYSKEYDOWN: usize = 0x0104;
    const WM_SYSKEYUP: usize = 0x0105;
    const WM_QUIT: u32 = 0x0012;
    const LLKHF_INJECTED: u32 = 0x10;
    const VK_MENU: i32 = 0x12;
    const VK_CONTROL: i32 = 0x11;

    #[repr(C)]
    struct KbdLlHookStruct {
        vk_code: u32,
        scan_code: u32,
        flags: u32,
        time: u32,
        dw_extra_info: usize,
    }

    #[repr(C)]
    struct Msg {
        hwnd: isize,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt_x: i32,
        pt_y: i32,
    }

    type HookProc = unsafe extern "system" fn(i32, usize, isize) -> isize;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetWindowsHookExW(id_hook: i32, lpfn: HookProc, hmod: isize, dw_thread_id: u32)
            -> isize;
        fn UnhookWindowsHookEx(hhk: isize) -> i32;
        fn CallNextHookEx(hhk: isize, n_code: i32, w_param: usize, l_param: isize) -> isize;
        fn GetMessageW(
            lp_msg: *mut Msg,
            h_wnd: isize,
            w_msg_filter_min: u32,
            w_msg_filter_max: u32,
        ) -> i32;
        fn PostThreadMessageW(
            id_thread: u32,
            msg: u32,
            w_param: usize,
            l_param: isize,
        ) -> i32;
        fn GetAsyncKeyState(v_key: i32) -> i16;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
    }

    static ACTIVE_TARGET: OnceLock<Mutex<Option<ViewerHandle>>> = OnceLock::new();

    fn active_target() -> &'static Mutex<Option<ViewerHandle>> {
        ACTIVE_TARGET.get_or_init(|| Mutex::new(None))
    }

    unsafe extern "system" fn ll_keyboard_proc(
        n_code: i32,
        w_param: usize,
        l_param: isize,
    ) -> isize {
        if n_code >= 0 && l_param != 0 {
            let kb = unsafe { &*(l_param as *const KbdLlHookStruct) };
            // Never intercept injected events.
            if (kb.flags & LLKHF_INJECTED) == 0 {
                let down = matches!(w_param, WM_KEYDOWN | WM_SYSKEYDOWN);
                let up = matches!(w_param, WM_KEYUP | WM_SYSKEYUP);
                if down || up {
                    let alt_down = unsafe { (GetAsyncKeyState(VK_MENU) as u16 & 0x8000) != 0 };
                    let ctrl_down = unsafe { (GetAsyncKeyState(VK_CONTROL) as u16 & 0x8000) != 0 };
                    if should_grab_windows_key(kb.vk_code, alt_down, ctrl_down) {
                        if let Some(code) = vk_to_system_unified_key(kb.vk_code) {
                            if let Ok(guard) = active_target().try_lock() {
                                if let Some(handle) = guard.as_ref() {
                                    handle.send_control(ControlMsg::KeyEvent { code, down });
                                    return 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        unsafe { CallNextHookEx(0, n_code, w_param, l_param) }
    }

    pub struct SystemKeyGrabber {
        handle: ViewerHandle,
        hook_thread: Option<(u32, std::thread::JoinHandle<()>)>,
    }

    impl SystemKeyGrabber {
        pub fn new(handle: ViewerHandle) -> Self {
            Self {
                handle,
                hook_thread: None,
            }
        }

        pub fn set_active(&mut self, active: bool) {
            if active {
                if let Ok(mut g) = active_target().lock() {
                    *g = Some(self.handle.clone());
                }
                if self.hook_thread.is_none() {
                    let (tid_tx, tid_rx) = std::sync::mpsc::sync_channel::<Option<u32>>(1);
                    let join = std::thread::spawn(move || unsafe {
                        let hook = SetWindowsHookExW(WH_KEYBOARD_LL, ll_keyboard_proc, 0, 0);
                        if hook == 0 {
                            let _ = tid_tx.send(None);
                            return;
                        }
                        let tid = GetCurrentThreadId();
                        let _ = tid_tx.send(Some(tid));
                        let mut msg: Msg = std::mem::zeroed();
                        while GetMessageW(&mut msg, 0, 0, 0) > 0 {}
                        let _ = UnhookWindowsHookEx(hook);
                    });
                    if let Ok(Some(tid)) = tid_rx.recv() {
                        self.hook_thread = Some((tid, join));
                    } else {
                        let _ = join.join();
                    }
                }
            } else {
                self.stop();
            }
        }

        fn stop(&mut self) {
            if let Ok(mut g) = active_target().lock() {
                *g = None;
            }
            if let Some((tid, join)) = self.hook_thread.take() {
                unsafe {
                    let _ = PostThreadMessageW(tid, WM_QUIT, 0, 0);
                }
                let _ = join.join();
            }
        }
    }

    impl Drop for SystemKeyGrabber {
        fn drop(&mut self) {
            self.stop();
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use super::*;

    pub struct SystemKeyGrabber;

    impl SystemKeyGrabber {
        pub fn new(_handle: ViewerHandle) -> Self {
            Self
        }

        pub fn set_active(&mut self, _active: bool) {}
    }
}

pub use imp::SystemKeyGrabber;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_system_key_grab_filter_matches_expected_shortcuts() {
        assert_eq!(vk_to_system_unified_key(0x5B), Some(UnifiedKeyCode::MetaLeft));
        assert_eq!(vk_to_system_unified_key(0x09), Some(UnifiedKeyCode::Tab));
        assert_eq!(vk_to_system_unified_key(0x2C), Some(UnifiedKeyCode::PrintScreen));

        // Win keys & PrintScreen are always grabbed when grab mode is enabled.
        assert!(should_grab_windows_key(0x5B, false, false));
        assert!(should_grab_windows_key(0x2C, false, false));
        // Tab is ONLY grabbed with Alt (so plain Tab still goes through normal key path).
        assert!(!should_grab_windows_key(0x09, false, false));
        assert!(should_grab_windows_key(0x09, true, false));
        // Escape is only grabbed with Alt or Ctrl (Alt+Esc, Ctrl+Esc, Ctrl+Shift+Esc).
        assert!(!should_grab_windows_key(0x1B, false, false));
        assert!(should_grab_windows_key(0x1B, false, true));
        assert!(should_grab_windows_key(0x1B, true, false));
    }
}
