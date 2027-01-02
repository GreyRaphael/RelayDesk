use relaydesk_core::viewer::ViewerHandle;
use relaydesk_proto::{ControlMsg, UnifiedKeyCode};

/// Snapshot of physical left/right modifier states queried on the hook thread via `GetAsyncKeyState`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PhysicalModifiers {
    pub ctrl_left: bool,
    pub ctrl_right: bool,
    pub alt_left: bool,
    pub alt_right: bool,
    pub shift_left: bool,
    pub shift_right: bool,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl PhysicalModifiers {
    pub const fn any_ctrl(self) -> bool {
        self.ctrl_left || self.ctrl_right
    }

    pub const fn any_alt(self) -> bool {
        self.alt_left || self.alt_right
    }
}

/// Ordered modifier `down: true` messages to emit immediately ahead of any grabbed non-Win key
/// (`Space` / `Tab` / `Escape` / `F4` / `F10` / `PrintScreen` / `Win+*`) on the hook thread so it
/// never races ahead of delayed UI-thread `WM_KEYDOWN`/`WM_SYSKEYDOWN` modifier events.
///
/// Repeating an already-down modifier is idempotent on Windows/Linux hosts; the matching
/// key-up still flows cleanly from the UI thread (or `release_all` on blur).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn modifier_sync_prefix(
    code: UnifiedKeyCode,
    down: bool,
    mods: PhysicalModifiers,
) -> Vec<UnifiedKeyCode> {
    if !down || matches!(code, UnifiedKeyCode::MetaLeft | UnifiedKeyCode::MetaRight) {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(4);
    if mods.ctrl_left {
        out.push(UnifiedKeyCode::ControlLeft);
    }
    if mods.ctrl_right {
        out.push(UnifiedKeyCode::ControlRight);
    }
    if mods.alt_left {
        out.push(UnifiedKeyCode::AltLeft);
    }
    if mods.alt_right {
        out.push(UnifiedKeyCode::AltRight);
    }
    if mods.shift_left {
        out.push(UnifiedKeyCode::ShiftLeft);
    }
    if mods.shift_right {
        out.push(UnifiedKeyCode::ShiftRight);
    }
    out
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const fn is_non_win_modifier_vk(vk: u32) -> bool {
    matches!(vk, 0x10 | 0x11 | 0x12 | 0xA0..=0xA5)
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const fn is_modifier_code(code: UnifiedKeyCode) -> bool {
    use UnifiedKeyCode::*;
    matches!(
        code,
        ControlLeft | ControlRight | AltLeft | AltRight | ShiftLeft | ShiftRight | MetaLeft | MetaRight
    )
}

/// Map Win32 low-level hook `(vk, scan, extended)` to `UnifiedKeyCode`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const fn vk_to_unified_key(vk: u32, scan: u32, extended: bool) -> Option<UnifiedKeyCode> {
    use UnifiedKeyCode::*;
    Some(match vk {
        0x03 | 0x13 => Pause, // VK_CANCEL (Ctrl+Break) / VK_PAUSE
        0x08 => Backspace,
        0x09 => Tab,
        0x0D => {
            if extended {
                NumpadEnter
            } else {
                Enter
            }
        }
        0x10 => {
            if scan == 0x36 {
                ShiftRight
            } else {
                ShiftLeft
            }
        }
        0x11 => {
            if extended {
                ControlRight
            } else {
                ControlLeft
            }
        }
        0x12 => {
            if extended {
                AltRight
            } else {
                AltLeft
            }
        }
        0x14 => CapsLock,
        0x1B => Escape,
        0x20 => Space,
        0x21 => PageUp,
        0x22 => PageDown,
        0x23 => End,
        0x24 => Home,
        0x25 => ArrowLeft,
        0x26 => ArrowUp,
        0x27 => ArrowRight,
        0x28 => ArrowDown,
        0x2C => PrintScreen,
        0x2D => Insert,
        0x2E => Delete,
        0x30 => Digit0,
        0x31 => Digit1,
        0x32 => Digit2,
        0x33 => Digit3,
        0x34 => Digit4,
        0x35 => Digit5,
        0x36 => Digit6,
        0x37 => Digit7,
        0x38 => Digit8,
        0x39 => Digit9,
        0x41 => KeyA,
        0x42 => KeyB,
        0x43 => KeyC,
        0x44 => KeyD,
        0x45 => KeyE,
        0x46 => KeyF,
        0x47 => KeyG,
        0x48 => KeyH,
        0x49 => KeyI,
        0x4A => KeyJ,
        0x4B => KeyK,
        0x4C => KeyL,
        0x4D => KeyM,
        0x4E => KeyN,
        0x4F => KeyO,
        0x50 => KeyP,
        0x51 => KeyQ,
        0x52 => KeyR,
        0x53 => KeyS,
        0x54 => KeyT,
        0x55 => KeyU,
        0x56 => KeyV,
        0x57 => KeyW,
        0x58 => KeyX,
        0x59 => KeyY,
        0x5A => KeyZ,
        0x5B => MetaLeft,
        0x5C => MetaRight,
        0x5D => ContextMenu,
        0x60 => Numpad0,
        0x61 => Numpad1,
        0x62 => Numpad2,
        0x63 => Numpad3,
        0x64 => Numpad4,
        0x65 => Numpad5,
        0x66 => Numpad6,
        0x67 => Numpad7,
        0x68 => Numpad8,
        0x69 => Numpad9,
        0x6A => NumpadMultiply,
        0x6B => NumpadAdd,
        0x6D => NumpadSubtract,
        0x6E => NumpadDecimal,
        0x6F => NumpadDivide,
        0x70 => F1,
        0x71 => F2,
        0x72 => F3,
        0x73 => F4,
        0x74 => F5,
        0x75 => F6,
        0x76 => F7,
        0x77 => F8,
        0x78 => F9,
        0x79 => F10,
        0x7A => F11,
        0x7B => F12,
        0x90 => NumLock,
        0x91 => ScrollLock,
        0xA0 => ShiftLeft,
        0xA1 => ShiftRight,
        0xA2 => ControlLeft,
        0xA3 => ControlRight,
        0xA4 => AltLeft,
        0xA5 => AltRight,
        0xBA => Semicolon,
        0xBB => Equal,
        0xBC => Comma,
        0xBD => Minus,
        0xBE => Period,
        0xBF => Slash,
        0xC0 => Backquote,
        0xDB => BracketLeft,
        0xDC => Backslash,
        0xDD => BracketRight,
        0xDE => Quote,
        _ => return None,
    })
}

/// Decides whether an intercepted Windows low-level key event should be swallowed locally
/// and forwarded to the active remote desktop session instead.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const fn should_grab_windows_key(
    vk: u32,
    alt_down: bool,
    ctrl_down: bool,
    win_held: bool,
) -> bool {
    match vk {
        // Windows keys (Start menu & Win+* combinations)
        0x5B | 0x5C => true,
        // PrintScreen
        0x2C => true,
        // F10 (prevents NSH's `WM_SYSKEYUP(VK_F10) -> SC_KEYMENU` local menu focus trap)
        0x79 => true,
        // Ctrl+Space / Win+Space (remote IME toggle & language switch)
        0x20 => ctrl_down || win_held,
        // Alt+Tab / Alt+Shift+Tab
        0x09 => alt_down,
        // Alt+Esc / Ctrl+Esc / Ctrl+Shift+Esc
        0x1B => alt_down || ctrl_down,
        // Alt+F4 (prevents NSH's hardcoded `closes_window` from closing local RelayDesk)
        0x73 => alt_down,
        // Grab secondary keys of `Win+*` chords on the hook thread to avoid `Win up` overtaking them.
        _ => win_held && !is_non_win_modifier_vk(vk),
    }
}

/// Tracks system keys whose key-down was swallowed by `WH_KEYBOARD_LL` so their matching
/// key-up is ALWAYS swallowed and forwarded even if the user releases `Alt`/`Ctrl`/`Win` before
/// releasing the secondary key (preventing stuck keys on the remote host).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Default)]
pub struct GrabbedKeyTracker {
    swallowed_bits: [std::sync::atomic::AtomicU64; 2],
    synthesized_mod_mask: std::sync::atomic::AtomicU8,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl GrabbedKeyTracker {
    pub const fn new() -> Self {
        Self {
            swallowed_bits: [
                std::sync::atomic::AtomicU64::new(0),
                std::sync::atomic::AtomicU64::new(0),
            ],
            synthesized_mod_mask: std::sync::atomic::AtomicU8::new(0),
        }
    }

    const fn code_slot(code: UnifiedKeyCode) -> (usize, u64) {
        let idx = code as usize;
        (idx / 64, 1u64 << (idx % 64))
    }

    const fn mod_code_bit(code: UnifiedKeyCode) -> u8 {
        match code {
            UnifiedKeyCode::ControlLeft => 1 << 0,
            UnifiedKeyCode::ControlRight => 1 << 1,
            UnifiedKeyCode::AltLeft => 1 << 2,
            UnifiedKeyCode::AltRight => 1 << 3,
            UnifiedKeyCode::ShiftLeft => 1 << 4,
            UnifiedKeyCode::ShiftRight => 1 << 5,
            _ => 0,
        }
    }

    const ALL_MODS: [UnifiedKeyCode; 6] = [
        UnifiedKeyCode::ControlLeft,
        UnifiedKeyCode::ControlRight,
        UnifiedKeyCode::AltLeft,
        UnifiedKeyCode::AltRight,
        UnifiedKeyCode::ShiftLeft,
        UnifiedKeyCode::ShiftRight,
    ];

    fn has_swallowed(&self, code: UnifiedKeyCode) -> bool {
        let (word, bit) = Self::code_slot(code);
        (self.swallowed_bits[word].load(std::sync::atomic::Ordering::Acquire) & bit) != 0
    }

    fn win_swallowed(&self) -> bool {
        self.has_swallowed(UnifiedKeyCode::MetaLeft)
            || self.has_swallowed(UnifiedKeyCode::MetaRight)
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
        self.decide_with_focus(vk, 0, false, down, alt_down, ctrl_down, true)
    }

    /// Inspect whether `(vk, scan, extended, down)` should be intercepted without mutating state.
    #[allow(clippy::too_many_arguments)]
    pub fn peek_with_focus(
        &self,
        vk: u32,
        scan: u32,
        extended: bool,
        down: bool,
        alt_down: bool,
        ctrl_down: bool,
        window_focused: bool,
    ) -> Option<UnifiedKeyCode> {
        let code = vk_to_unified_key(vk, scan, extended)?;
        let win_held = self.win_swallowed();
        if down {
            if window_focused && should_grab_windows_key(vk, alt_down, ctrl_down, win_held) {
                return Some(code);
            }
            None
        } else if self.has_swallowed(code)
            || (window_focused && should_grab_windows_key(vk, alt_down, ctrl_down, win_held))
        {
            Some(code)
        } else {
            None
        }
    }

    /// Record a successfully dispatched swallowed key transition in `swallowed_bits`.
    pub fn commit(&self, code: UnifiedKeyCode, down: bool) {
        use std::sync::atomic::Ordering;
        let (word, bit) = Self::code_slot(code);
        if down {
            self.swallowed_bits[word].fetch_or(bit, Ordering::AcqRel);
        } else {
            self.swallowed_bits[word].fetch_and(!bit, Ordering::AcqRel);
        }
    }

    /// Record modifiers synthesized by `modifier_sync_prefix` so `stop()` can release them.
    pub fn record_synthesized_mods(&self, mods: &[UnifiedKeyCode]) {
        let mut bits = 0u8;
        for &m in mods {
            bits |= Self::mod_code_bit(m);
        }
        if bits != 0 {
            self.synthesized_mod_mask
                .fetch_or(bits, std::sync::atomic::Ordering::AcqRel);
        }
    }

    /// Clear a synthesized modifier bit once the real physical modifier key-up passes through.
    pub fn clear_synthesized_mod_code(&self, code: UnifiedKeyCode) {
        let bit = Self::mod_code_bit(code);
        if bit != 0 {
            self.synthesized_mod_mask
                .fetch_and(!bit, std::sync::atomic::Ordering::AcqRel);
        }
    }

    /// Atomically drain every currently swallowed key and synthesized modifier (non-modifiers
    /// first, then `MetaLeft`/`MetaRight`, then synthesized modifiers) for clean teardown.
    pub fn drain_swallowed(&self) -> Vec<UnifiedKeyCode> {
        use std::sync::atomic::Ordering;
        let lo = self.swallowed_bits[0].swap(0, Ordering::AcqRel);
        let hi = self.swallowed_bits[1].swap(0, Ordering::AcqRel);
        let mod_mask = self.synthesized_mod_mask.swap(0, Ordering::AcqRel);
        if lo == 0 && hi == 0 && mod_mask == 0 {
            return Vec::new();
        }
        let words = [lo, hi];
        let mut out = Vec::new();
        for code in UnifiedKeyCode::ALL {
            if is_modifier_code(code) {
                continue;
            }
            let (w, bit) = Self::code_slot(code);
            if (words[w] & bit) != 0 {
                out.push(code);
            }
        }
        for meta in [UnifiedKeyCode::MetaLeft, UnifiedKeyCode::MetaRight] {
            let (w, bit) = Self::code_slot(meta);
            if (words[w] & bit) != 0 {
                out.push(meta);
            }
        }
        for code in Self::ALL_MODS {
            if (mod_mask & Self::mod_code_bit(code)) != 0 && !out.contains(&code) {
                out.push(code);
            }
        }
        out
    }

    /// Evaluate a low-level hook key event taking into account whether RelayDesk currently holds
    /// the OS foreground window.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub fn decide_with_focus(
        &self,
        vk: u32,
        scan: u32,
        extended: bool,
        down: bool,
        alt_down: bool,
        ctrl_down: bool,
        window_focused: bool,
    ) -> Option<UnifiedKeyCode> {
        let code =
            self.peek_with_focus(vk, scan, extended, down, alt_down, ctrl_down, window_focused)?;
        self.commit(code, down);
        Some(code)
    }

    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub fn clear(&self) {
        use std::sync::atomic::Ordering;
        self.swallowed_bits[0].store(0, Ordering::Release);
        self.swallowed_bits[1].store(0, Ordering::Release);
        self.synthesized_mod_mask.store(0, Ordering::Release);
    }
}

/// Dispatch a low-level hook event through `send`, committing `tracker` ONLY when `send`
/// actually succeeds (returns `true`). Returns `true` if the event should be swallowed.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub fn dispatch_hook_key(
    tracker: &GrabbedKeyTracker,
    vk: u32,
    scan: u32,
    extended: bool,
    down: bool,
    mods: PhysicalModifiers,
    alt_flag: bool,
    window_focused: bool,
    send: impl FnOnce(&[ControlMsg]) -> bool,
) -> bool {
    let alt_down = alt_flag || mods.any_alt();
    let ctrl_down = mods.any_ctrl();
    if !down
        && let Some(c) = vk_to_unified_key(vk, scan, extended)
    {
        tracker.clear_synthesized_mod_code(c);
    }
    let Some(code) =
        tracker.peek_with_focus(vk, scan, extended, down, alt_down, ctrl_down, window_focused)
    else {
        return false;
    };
    let prefix = modifier_sync_prefix(code, down, mods);
    let mut batch = Vec::with_capacity(prefix.len() + 1);
    for &m in &prefix {
        batch.push(ControlMsg::KeyEvent {
            code: m,
            down: true,
        });
    }
    batch.push(ControlMsg::KeyEvent { code, down });
    if send(&batch) {
        tracker.record_synthesized_mods(&prefix);
        tracker.commit(code, down);
        true
    } else {
        false
    }
}

/// Release every key still marked swallowed in `tracker` in one idempotent drain.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn release_swallowed_keys(tracker: &GrabbedKeyTracker, mut send: impl FnMut(ControlMsg)) {
    for code in tracker.drain_swallowed() {
        send(ControlMsg::KeyEvent { code, down: false });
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
    const PM_NOREMOVE: u32 = 0x0000;
    const LLKHF_EXTENDED: u32 = 0x01;
    const LLKHF_INJECTED: u32 = 0x10;
    const LLKHF_ALTDOWN: u32 = 0x20;
    const VK_MENU: i32 = 0x12;
    const VK_CONTROL: i32 = 0x11;
    const VK_LSHIFT: i32 = 0xA0;
    const VK_RSHIFT: i32 = 0xA1;
    const VK_LCONTROL: i32 = 0xA2;
    const VK_RCONTROL: i32 = 0xA3;
    const VK_LMENU: i32 = 0xA4;
    const VK_RMENU: i32 = 0xA5;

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
        fn PeekMessageW(
            lp_msg: *mut Msg,
            h_wnd: isize,
            w_msg_filter_min: u32,
            w_msg_filter_max: u32,
            w_remove_msg: u32,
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
                    let is_down = |v: i32| unsafe { (GetAsyncKeyState(v) as u16 & 0x8000) != 0 };
                    let mut mods = PhysicalModifiers {
                        ctrl_left: is_down(VK_LCONTROL),
                        ctrl_right: is_down(VK_RCONTROL),
                        alt_left: is_down(VK_LMENU),
                        alt_right: is_down(VK_RMENU),
                        shift_left: is_down(VK_LSHIFT),
                        shift_right: is_down(VK_RSHIFT),
                    };
                    if !mods.any_ctrl() && is_down(VK_CONTROL) {
                        mods.ctrl_left = true;
                    }
                    let alt_flag = (kb.flags & LLKHF_ALTDOWN) != 0;
                    if !mods.any_alt() && (alt_flag || is_down(VK_MENU)) {
                        mods.alt_left = true;
                    }
                    let extended = (kb.flags & LLKHF_EXTENDED) != 0;
                    let focused = unsafe { is_current_process_foreground() };
                    let swallowed = dispatch_hook_key(
                        &SWALLOWED_TRACKER,
                        kb.vk_code,
                        kb.scan_code,
                        extended,
                        down,
                        mods,
                        alt_flag,
                        focused,
                        |msgs| {
                            if let Ok(guard) = active_target().try_lock()
                                && let Some(handle) = guard.as_ref()
                            {
                                for msg in msgs {
                                    handle.send_control(msg.clone());
                                }
                                return true;
                            }
                            false
                        },
                    );
                    if swallowed {
                        return 1;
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
                        let mut msg: Msg = std::mem::zeroed();
                        // Force creation of the thread message queue before publishing `tid` so
                        // `stop()` calling `PostThreadMessageW(tid, WM_QUIT, ...)` cannot fail
                        // with ERROR_INVALID_THREAD_ID before `GetMessageW` runs.
                        let _ = PeekMessageW(&mut msg, 0, 0, 0, PM_NOREMOVE);
                        let _ = tid_tx.send(Some(tid));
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
            let prev_handle = active_target().lock().ok().and_then(|mut g| g.take());
            if let Some((tid, join)) = self.hook_thread.take() {
                let mut posted = false;
                for _ in 0..50 {
                    if join.is_finished() {
                        posted = true;
                        break;
                    }
                    if unsafe { PostThreadMessageW(tid, WM_QUIT, 0, 0) } != 0 {
                        posted = true;
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                if posted {
                    let _ = join.join();
                } else {
                    tracing::warn!(
                        tid,
                        "failed to post WM_QUIT to key_grab hook thread; detaching to avoid deadlock"
                    );
                }
            }
            if let Some(handle) = prev_handle {
                release_swallowed_keys(&SWALLOWED_TRACKER, |msg| handle.send_control(msg));
            } else {
                SWALLOWED_TRACKER.clear();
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
        assert_eq!(vk_to_unified_key(0x5B, 0x5B, true), Some(UnifiedKeyCode::MetaLeft));
        assert_eq!(vk_to_unified_key(0x09, 0x0F, false), Some(UnifiedKeyCode::Tab));
        assert_eq!(vk_to_unified_key(0x2C, 0x37, true), Some(UnifiedKeyCode::PrintScreen));
        assert_eq!(vk_to_unified_key(0x03, 0x46, true), Some(UnifiedKeyCode::Pause));
        assert_eq!(vk_to_unified_key(0x0D, 0x1C, true), Some(UnifiedKeyCode::NumpadEnter));
        assert_eq!(vk_to_unified_key(0x0D, 0x1C, false), Some(UnifiedKeyCode::Enter));

        // Win keys, PrintScreen, and F10 are always grabbed when grab mode is enabled.
        assert!(should_grab_windows_key(0x5B, false, false, false));
        assert!(should_grab_windows_key(0x2C, false, false, false));
        assert!(should_grab_windows_key(0x79, false, false, false));
        // Tab is ONLY grabbed with Alt (or while Win is held).
        assert!(!should_grab_windows_key(0x09, false, false, false));
        assert!(should_grab_windows_key(0x09, true, false, false));
        // Escape is only grabbed with Alt or Ctrl (Alt+Esc, Ctrl+Esc, Ctrl+Shift+Esc).
        assert!(!should_grab_windows_key(0x1B, false, false, false));
        assert!(should_grab_windows_key(0x1B, false, true, false));
        assert!(should_grab_windows_key(0x1B, true, false, false));
        // Alt+F4 is grabbed; plain F4 is not.
        assert!(!should_grab_windows_key(0x73, false, false, false));
        assert!(should_grab_windows_key(0x73, true, false, false));
        // Plain Space is not grabbed; Ctrl+Space and Win+Space are grabbed for remote IME switching.
        assert!(!should_grab_windows_key(0x20, false, false, false));
        assert!(should_grab_windows_key(0x20, false, true, false));
        // While Win is held, secondary keys (e.g. R/Space/S) are grabbed, but Shift/Ctrl/Alt are not.
        assert!(should_grab_windows_key(0x52, false, false, true));
        assert!(should_grab_windows_key(0x20, false, false, true));
        assert!(!should_grab_windows_key(0xA0, false, false, true));
        assert!(!should_grab_windows_key(0xA2, false, false, true));
        assert!(!should_grab_windows_key(0xA4, false, false, true));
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

        // Ctrl+Space: releasing Ctrl before Space still swallows & releases Space cleanly.
        assert_eq!(
            tracker.decide(0x20, true, false, true),
            Some(UnifiedKeyCode::Space)
        );
        assert_eq!(
            tracker.decide(0x20, false, false, false),
            Some(UnifiedKeyCode::Space)
        );
        assert_eq!(tracker.decide(0x20, false, false, false), None);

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

        // Win+R / Win+Space: releasing Win before R still swallows & releases R cleanly.
        assert_eq!(
            tracker.decide(0x5B, true, false, false),
            Some(UnifiedKeyCode::MetaLeft)
        );
        assert_eq!(
            tracker.decide(0x52, true, false, false),
            Some(UnifiedKeyCode::KeyR)
        );
        assert_eq!(
            tracker.decide(0x5B, false, false, false),
            Some(UnifiedKeyCode::MetaLeft)
        );
        assert_eq!(
            tracker.decide(0x52, false, false, false),
            Some(UnifiedKeyCode::KeyR)
        );
        assert_eq!(tracker.decide(0x52, false, false, false), None);

        // When RelayDesk is NOT the foreground window, Win / Alt+Tab / PrintScreen / F10 pass
        // straight through to the local OS instead of being hijacked globally.
        assert_eq!(tracker.decide_with_focus(0x5B, 0x5B, true, true, false, false, false), None);
        assert_eq!(tracker.decide_with_focus(0x09, 0x0F, false, true, true, false, false), None);
        assert_eq!(tracker.decide_with_focus(0x2C, 0x37, true, true, false, false, false), None);
        assert_eq!(tracker.decide_with_focus(0x79, 0x44, false, true, false, false, false), None);

        // If Win went down while focused and focus then moved away before key-up, the matching
        // key-up must still be released cleanly so remote Win does not stick.
        assert_eq!(
            tracker.decide_with_focus(0x5B, 0x5B, true, true, false, false, true),
            Some(UnifiedKeyCode::MetaLeft)
        );
        assert_eq!(
            tracker.decide_with_focus(0x5B, 0x5B, true, false, false, false, false),
            Some(UnifiedKeyCode::MetaLeft)
        );
        assert_eq!(tracker.decide_with_focus(0x5B, 0x5B, true, false, false, false, false), None);
    }

    #[test]
    fn hook_dispatch_orders_modifiers_preserves_mask_on_failure_and_drains_on_stop() {
        let tracker = GrabbedKeyTracker::new();
        let right_ctrl_shift = PhysicalModifiers {
            ctrl_right: true,
            shift_right: true,
            ..Default::default()
        };

        // Failed dispatch (e.g. try_lock contention / target None) MUST NOT mutate swallowed_bits.
        let swallowed = dispatch_hook_key(
            &tracker,
            0x1B,
            0x01,
            false,
            true,
            right_ctrl_shift,
            false,
            true,
            |_| false,
        );
        assert!(!swallowed);
        assert!(tracker.drain_swallowed().is_empty());

        // Successful CtrlRight+ShiftRight+Esc emits modifiers ahead of Escape using exact side keys.
        let mut sent = Vec::new();
        let swallowed = dispatch_hook_key(
            &tracker,
            0x1B,
            0x01,
            false,
            true,
            right_ctrl_shift,
            false,
            true,
            |msgs| {
                sent.extend_from_slice(msgs);
                true
            },
        );
        assert!(swallowed);
        assert_eq!(
            sent,
            vec![
                ControlMsg::KeyEvent {
                    code: UnifiedKeyCode::ControlRight,
                    down: true,
                },
                ControlMsg::KeyEvent {
                    code: UnifiedKeyCode::ShiftRight,
                    down: true,
                },
                ControlMsg::KeyEvent {
                    code: UnifiedKeyCode::Escape,
                    down: true,
                },
            ]
        );

        // Shift+F10 emits ShiftLeft ahead of F10.
        sent.clear();
        let shift_left = PhysicalModifiers {
            shift_left: true,
            ..Default::default()
        };
        assert!(dispatch_hook_key(
            &tracker,
            0x79,
            0x44,
            false,
            true,
            shift_left,
            false,
            true,
            |msgs| {
                sent.extend_from_slice(msgs);
                true
            },
        ));
        assert_eq!(
            sent,
            vec![
                ControlMsg::KeyEvent {
                    code: UnifiedKeyCode::ShiftLeft,
                    down: true,
                },
                ControlMsg::KeyEvent {
                    code: UnifiedKeyCode::F10,
                    down: true,
                },
            ]
        );
        assert!(dispatch_hook_key(
            &tracker,
            0x79,
            0x44,
            false,
            false,
            PhysicalModifiers::default(),
            false,
            true,
            |_| true,
        ));
        assert!(!dispatch_hook_key(
            &tracker,
            0xA0,
            0x2A,
            false,
            false,
            PhysicalModifiers::default(),
            false,
            true,
            |_| false,
        ));

        // CtrlLeft+Space emits ControlLeft ahead of Space, then releases both cleanly.
        sent.clear();
        let ctrl_left = PhysicalModifiers {
            ctrl_left: true,
            ..Default::default()
        };
        assert!(dispatch_hook_key(
            &tracker,
            0x20,
            0x39,
            false,
            true,
            ctrl_left,
            false,
            true,
            |msgs| {
                sent.extend_from_slice(msgs);
                true
            },
        ));
        assert_eq!(
            sent,
            vec![
                ControlMsg::KeyEvent {
                    code: UnifiedKeyCode::ControlLeft,
                    down: true,
                },
                ControlMsg::KeyEvent {
                    code: UnifiedKeyCode::Space,
                    down: true,
                },
            ]
        );
        assert!(dispatch_hook_key(
            &tracker,
            0x20,
            0x39,
            false,
            false,
            PhysicalModifiers::default(),
            false,
            true,
            |_| true,
        ));
        assert!(!dispatch_hook_key(
            &tracker,
            0xA2,
            0x1D,
            false,
            false,
            PhysicalModifiers::default(),
            false,
            true,
            |_| false,
        ));

        // Failed key-up keeps the swallowed bit set so stop() can still release it.
        let up_swallowed = dispatch_hook_key(
            &tracker,
            0x1B,
            0x01,
            false,
            false,
            PhysicalModifiers::default(),
            false,
            false,
            |_| false,
        );
        assert!(!up_swallowed);

        // Real ShiftRight key-up clears its synthesized bit; Win+S down + stop() then drains
        // non-modifiers (Escape, KeyS), then MetaLeft, then still-held ControlRight.
        assert!(!dispatch_hook_key(
            &tracker,
            0xA1, // VK_RSHIFT
            0x36,
            false,
            false,
            PhysicalModifiers::default(),
            false,
            false,
            |_| false,
        ));
        assert!(dispatch_hook_key(
            &tracker,
            0x5B,
            0x5B,
            true,
            true,
            PhysicalModifiers::default(),
            false,
            true,
            |_| true,
        ));
        assert!(dispatch_hook_key(
            &tracker,
            0x53, // Win+S
            0x1F,
            false,
            true,
            PhysicalModifiers::default(),
            false,
            true,
            |_| true,
        ));
        let mut released = Vec::new();
        release_swallowed_keys(&tracker, |msg| released.push(msg));
        assert_eq!(
            released,
            vec![
                ControlMsg::KeyEvent {
                    code: UnifiedKeyCode::Escape,
                    down: false,
                },
                ControlMsg::KeyEvent {
                    code: UnifiedKeyCode::KeyS,
                    down: false,
                },
                ControlMsg::KeyEvent {
                    code: UnifiedKeyCode::MetaLeft,
                    down: false,
                },
                ControlMsg::KeyEvent {
                    code: UnifiedKeyCode::ControlRight,
                    down: false,
                },
            ]
        );
        released.clear();
        release_swallowed_keys(&tracker, |msg| released.push(msg));
        assert!(released.is_empty());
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
                mode: relaydesk_proto::SessionMode::Desktop,
                video: Some(relaydesk_core::transport::FrameChannel::from_tcp(c_vid.unwrap())),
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
