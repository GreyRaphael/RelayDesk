use relaydesk_core::viewer::ViewerHandle;
use relaydesk_proto::UnifiedKeyCode;

/// Map Windows virtual-key codes that belong to OS-level system shortcuts to `UnifiedKeyCode`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const fn vk_to_system_unified_key(vk: u32) -> Option<UnifiedKeyCode> {
    match vk {
        0x5B => Some(UnifiedKeyCode::MetaLeft),    // VK_LWIN
        0x5C => Some(UnifiedKeyCode::MetaRight),   // VK_RWIN
        0x09 => Some(UnifiedKeyCode::Tab),         // VK_TAB
        0x1B => Some(UnifiedKeyCode::Escape),      // VK_ESCAPE
        0x2C => Some(UnifiedKeyCode::PrintScreen), // VK_SNAPSHOT
        0x5D => Some(UnifiedKeyCode::ContextMenu), // VK_APPS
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

/// Tracks system keys whose key-down was swallowed by `WH_KEYBOARD_LL` so their matching
/// key-up is ALWAYS swallowed and forwarded even if the user releases `Alt`/`Ctrl` before
/// releasing `Tab`/`Esc` (preventing stuck keys on the remote host).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Default)]
pub struct GrabbedKeyTracker {
    swallowed_mask: std::sync::atomic::AtomicU8,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl GrabbedKeyTracker {
    pub const fn new() -> Self {
        Self {
            swallowed_mask: std::sync::atomic::AtomicU8::new(0),
        }
    }

    const fn vk_bit(vk: u32) -> u8 {
        match vk {
            0x5B => 1 << 0, // VK_LWIN
            0x5C => 1 << 1, // VK_RWIN
            0x09 => 1 << 2, // VK_TAB
            0x1B => 1 << 3, // VK_ESCAPE
            0x2C => 1 << 4, // VK_SNAPSHOT
            0x5D => 1 << 5, // VK_APPS
            _ => 0,
        }
    }

    /// Evaluate a low-level hook key event assuming the RelayDesk window is foreground.
    #[cfg(test)]
    pub fn decide(
        &self,
        vk: u32,
        down: bool,
        alt_down: bool,
        ctrl_down: bool,
    ) -> Option<UnifiedKeyCode> {
        self.decide_with_focus(vk, down, alt_down, ctrl_down, true)
    }

    /// Evaluate a low-level hook key event taking into account whether RelayDesk currently holds
    /// the OS foreground window:
    /// - Key-downs are ONLY intercepted while `window_focused == true` so switching to another
    ///   local app (Chrome, VS Code, Taskbar) never hijacks local `Win` / `Alt+Tab` / `PrintScreen`.
    /// - Matching key-ups for any key whose down WAS already swallowed are ALWAYS forwarded so
    ///   the remote host never ends up with a stuck system key.
    pub fn decide_with_focus(
        &self,
        vk: u32,
        down: bool,
        alt_down: bool,
        ctrl_down: bool,
        window_focused: bool,
    ) -> Option<UnifiedKeyCode> {
        use std::sync::atomic::Ordering;
        let code = vk_to_system_unified_key(vk)?;
        let bit = Self::vk_bit(vk);
        if down {
            if window_focused && should_grab_windows_key(vk, alt_down, ctrl_down) {
                self.swallowed_mask.fetch_or(bit, Ordering::AcqRel);
                return Some(code);
            }
            None
        } else {
            let prev = self.swallowed_mask.fetch_and(!bit, Ordering::AcqRel);
            if (prev & bit) != 0
                || (window_focused && should_grab_windows_key(vk, alt_down, ctrl_down))
            {
                return Some(code);
            }
            None
        }
    }

    pub fn clear(&self) {
        self.swallowed_mask
            .store(0, std::sync::atomic::Ordering::Release);
    }
}

/// Returns `true` on platforms where OS-level system key grabbing (`Win` / `Alt+Tab`) is supported.
pub const fn supports_os_key_grab() -> bool {
    cfg!(target_os = "windows")
}

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use relaydesk_proto::ControlMsg;
    use std::sync::{Mutex, OnceLock};

    const WH_KEYBOARD_LL: i32 = 13;
    const WM_KEYDOWN: usize = 0x0100;
    const WM_KEYUP: usize = 0x0101;
    const WM_SYSKEYDOWN: usize = 0x0104;
    const WM_SYSKEYUP: usize = 0x0105;
    const WM_QUIT: u32 = 0x0012;
    const LLKHF_INJECTED: u32 = 0x10;
    const LLKHF_ALTDOWN: u32 = 0x20;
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
        fn SetWindowsHookExW(
            id_hook: i32,
            lpfn: HookProc,
            hmod: isize,
            dw_thread_id: u32,
        ) -> isize;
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
        fn GetForegroundWindow() -> isize;
        fn GetWindowThreadProcessId(hwnd: isize, lpdw_process_id: *mut u32) -> u32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
        fn GetCurrentProcessId() -> u32;
    }

    unsafe fn is_current_process_foreground() -> bool {
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd == 0 {
            return false;
        }
        let mut fg_pid: u32 = 0;
        let _ = unsafe { GetWindowThreadProcessId(hwnd, &mut fg_pid) };
        fg_pid != 0 && fg_pid == unsafe { GetCurrentProcessId() }
    }

    static ACTIVE_TARGET: OnceLock<Mutex<Option<ViewerHandle>>> = OnceLock::new();
    static SWALLOWED_TRACKER: GrabbedKeyTracker = GrabbedKeyTracker::new();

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
                    let alt_down = (kb.flags & LLKHF_ALTDOWN) != 0
                        || unsafe { (GetAsyncKeyState(VK_MENU) as u16 & 0x8000) != 0 };
                    let ctrl_down = unsafe { (GetAsyncKeyState(VK_CONTROL) as u16 & 0x8000) != 0 };
                    let focused = unsafe { is_current_process_foreground() };
                    if let Some(code) = SWALLOWED_TRACKER
                        .decide_with_focus(kb.vk_code, down, alt_down, ctrl_down, focused)
                    {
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
            SWALLOWED_TRACKER.clear();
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

    #[test]
    fn grabbed_key_tracker_releases_swallowed_keys_even_after_modifier_released() {
        let tracker = GrabbedKeyTracker::new();

        // Plain Tab is not swallowed.
        assert_eq!(tracker.decide(0x09, true, false, false), None);
        assert_eq!(tracker.decide(0x09, false, false, false), None);

        // Alt+Tab down is swallowed; even if Alt is released before Tab up, Tab up MUST still
        // be swallowed & forwarded so remote Tab never sticks down.
        assert_eq!(
            tracker.decide(0x09, true, true, false),
            Some(UnifiedKeyCode::Tab)
        );
        assert_eq!(
            tracker.decide(0x09, false, false, false),
            Some(UnifiedKeyCode::Tab)
        );
        // Subsequent plain Tab up is no longer swallowed.
        assert_eq!(tracker.decide(0x09, false, false, false), None);

        // Same for Ctrl+Shift+Esc when Ctrl is released before Escape.
        assert_eq!(
            tracker.decide(0x1B, true, false, true),
            Some(UnifiedKeyCode::Escape)
        );
        assert_eq!(
            tracker.decide(0x1B, false, false, false),
            Some(UnifiedKeyCode::Escape)
        );
        assert_eq!(tracker.decide(0x1B, false, false, false), None);

        // When RelayDesk is NOT the foreground window, Win / Alt+Tab / PrintScreen must pass
        // straight through to the local OS instead of being hijacked globally.
        assert_eq!(tracker.decide_with_focus(0x5B, true, false, false, false), None);
        assert_eq!(tracker.decide_with_focus(0x09, true, true, false, false), None);
        assert_eq!(tracker.decide_with_focus(0x2C, true, false, false, false), None);

        // If Win went down while focused and focus then moved away before key-up, the matching
        // key-up must still be released cleanly so remote Win does not stick.
        assert_eq!(
            tracker.decide_with_focus(0x5B, true, false, false, true),
            Some(UnifiedKeyCode::MetaLeft)
        );
        assert_eq!(
            tracker.decide_with_focus(0x5B, false, false, false, false),
            Some(UnifiedKeyCode::MetaLeft)
        );
        assert_eq!(tracker.decide_with_focus(0x5B, false, false, false, false), None);
    }

    #[test]
    fn send_shortcut_emits_atomic_key_combo_over_transport() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();

            let (c_vid, s_vid) = tokio::join!(
                tokio::net::TcpStream::connect(addr),
                listener.accept()
            );
            let (c_ctrl, s_ctrl) = tokio::join!(
                tokio::net::TcpStream::connect(addr),
                listener.accept()
            );

            let client_transport = relaydesk_core::transport::DualSessionTransport {
                kind: relaydesk_core::transport::TransportKind::LanDirect,
                video: relaydesk_core::transport::FrameChannel::from_tcp(c_vid.unwrap()),
                ctrl: relaydesk_core::transport::FrameChannel::from_tcp(c_ctrl.unwrap()),
            };
            let mut server_ctrl =
                relaydesk_core::transport::FrameChannel::from_tcp(s_ctrl.unwrap().0);
            let _server_vid = s_vid.unwrap().0;

            let (handle, _events) = relaydesk_core::viewer::ViewerSession::start_with_transport_and_codec(
                client_transport,
                relaydesk_core::codec::CodecPreference::SoftwareOnly,
            );

            // Empty slice is a no-op; non-empty emits a single atomic SendKeyCombo frame.
            handle.send_key_combo(vec![]);
            handle.send_key_combo(vec![UnifiedKeyCode::MetaLeft, UnifiedKeyCode::KeyD]);

            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
            let mut got_combo = None;
            while got_combo.is_none() {
                let frame = tokio::time::timeout_at(deadline, server_ctrl.rx.recv())
                    .await
                    .expect("timed out waiting for SendKeyCombo")
                    .unwrap()
                    .unwrap();
                if let relaydesk_proto::WireFrame::Control(
                    relaydesk_proto::ControlMsg::SendKeyCombo { keys },
                ) = frame
                {
                    got_combo = Some(keys);
                }
            }
            assert_eq!(
                got_combo,
                Some(vec![UnifiedKeyCode::MetaLeft, UnifiedKeyCode::KeyD])
            );
            handle.disconnect();
        });
    }
}
