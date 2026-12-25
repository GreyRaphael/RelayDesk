use anyhow::Result;
use relaydesk_proto::{ControlMsg, MouseButton, UnifiedKeyCode};

/// Recognized Windows OS-level shortcuts that need special handling (atomic `SendInput`,
/// `LockWorkStation`, Windows Shell CLSIDs, or `taskmgr.exe`) because Windows 10 blocks
/// synthetic `SendInput` for `Win+L`, non-UIAccess `Alt+Tab`, non-elevated `Ctrl+Shift+Esc`,
/// and any `SendInput` while an elevated window has foreground focus (UIPI).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsSystemShortcut {
    StartMenu,
    SwitchWindows,
    ShowDesktop,
    FileExplorer,
    RunDialog,
    LockScreen,
    TaskManager,
    PrintScreen,
}

/// Classify a toolbar shortcut chord into a recognized Windows system action, independent of
/// modifier ordering or left/right modifier variants.
pub fn classify_windows_shortcut(keys: &[UnifiedKeyCode]) -> Option<WindowsSystemShortcut> {
    use UnifiedKeyCode::*;
    if keys.is_empty() {
        return None;
    }

    let mut ctrl = false;
    let mut shift = false;
    let mut alt = false;
    let mut meta = false;
    let mut primary: Option<UnifiedKeyCode> = None;

    for &k in keys {
        match k {
            ControlLeft | ControlRight => ctrl = true,
            ShiftLeft | ShiftRight => shift = true,
            AltLeft | AltRight => alt = true,
            MetaLeft | MetaRight => meta = true,
            other => {
                if primary.is_some() {
                    return None;
                }
                primary = Some(other);
            }
        }
    }

    match (ctrl, shift, alt, meta, primary) {
        (false, false, false, true, None) => Some(WindowsSystemShortcut::StartMenu),
        (false, false, false, false, Some(PrintScreen)) => Some(WindowsSystemShortcut::PrintScreen),
        (false, false, true, false, Some(Tab)) => Some(WindowsSystemShortcut::SwitchWindows),
        (false, false, false, true, Some(KeyD)) => Some(WindowsSystemShortcut::ShowDesktop),
        (false, false, false, true, Some(KeyE)) => Some(WindowsSystemShortcut::FileExplorer),
        (false, false, false, true, Some(KeyR)) => Some(WindowsSystemShortcut::RunDialog),
        (false, false, false, true, Some(KeyL)) => Some(WindowsSystemShortcut::LockScreen),
        (true, true, false, false, Some(Escape)) => Some(WindowsSystemShortcut::TaskManager),
        _ => None,
    }
}

/// Returns the `(vk, scancode, is_extended)` tuples for Windows modifier keys that are NOT part
/// of `keys`, so the injector can release any stale/stuck remote modifiers before firing an
/// atomic shortcut chord.
pub fn stale_modifier_vks_for_chord(keys: &[UnifiedKeyCode]) -> Vec<(u16, u16, bool)> {
    use UnifiedKeyCode::*;
    const ALL_MODIFIERS: &[UnifiedKeyCode] = &[
        ControlLeft,
        ControlRight,
        ShiftLeft,
        ShiftRight,
        AltLeft,
        AltRight,
        MetaLeft,
        MetaRight,
    ];

    ALL_MODIFIERS
        .iter()
        .copied()
        .filter(|m| !keys.contains(m))
        .map(|m| {
            let (vk, ext) = m.to_windows_vk();
            (vk, m.to_windows_scancode(), ext)
        })
        .collect()
}

/// Tracks remotely-held modifier keys on a Windows host so raw `KeyEvent` streams (for example
/// from `SystemKeyGrabber` or a Linux/macOS viewer) can still intercept OS-blocked shortcuts
/// (`Win+L`, non-UIAccess `Alt+Tab`, non-elevated `Ctrl+Shift+Esc`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HeldWindowsModifiers {
    pub ctrl_left: bool,
    pub ctrl_right: bool,
    pub shift_left: bool,
    pub shift_right: bool,
    pub alt_left: bool,
    pub alt_right: bool,
    pub meta_left: bool,
    pub meta_right: bool,
}

impl HeldWindowsModifiers {
    /// Update modifier state for `code`/`down`. If pressing `code` completes an OS-blocked
    /// Windows shortcut, returns `Some((shortcut, held_modifiers_to_release))` and clears those
    /// modifier flags so they are released before invoking the native OS action.
    pub fn on_key_event(
        &mut self,
        code: UnifiedKeyCode,
        down: bool,
        running_as_local_system: bool,
    ) -> Option<(WindowsSystemShortcut, Vec<UnifiedKeyCode>)> {
        use UnifiedKeyCode::*;
        match code {
            ControlLeft => {
                self.ctrl_left = down;
                return None;
            }
            ControlRight => {
                self.ctrl_right = down;
                return None;
            }
            ShiftLeft => {
                self.shift_left = down;
                return None;
            }
            ShiftRight => {
                self.shift_right = down;
                return None;
            }
            AltLeft => {
                self.alt_left = down;
                return None;
            }
            AltRight => {
                self.alt_right = down;
                return None;
            }
            MetaLeft => {
                self.meta_left = down;
                return None;
            }
            MetaRight => {
                self.meta_right = down;
                return None;
            }
            _ => {}
        }

        if !down {
            return None;
        }

        let ctrl = self.ctrl_left || self.ctrl_right;
        let shift = self.shift_left || self.shift_right;
        let alt = self.alt_left || self.alt_right;
        let meta = self.meta_left || self.meta_right;

        // Win+L is unconditionally blocked by Windows for all synthetic SendInput calls.
        if code == KeyL && meta && !ctrl && !alt && !shift {
            let mut to_release = Vec::new();
            if self.meta_left {
                to_release.push(MetaLeft);
                self.meta_left = false;
            }
            if self.meta_right {
                to_release.push(MetaRight);
                self.meta_right = false;
            }
            return Some((WindowsSystemShortcut::LockScreen, to_release));
        }

        // Without LocalSystem/UIAccess, Windows 10 ignores SendInput for Alt+Tab and Ctrl+Shift+Esc.
        if !running_as_local_system {
            if code == Tab && alt && !ctrl && !meta {
                let mut to_release = Vec::new();
                if self.alt_left {
                    to_release.push(AltLeft);
                    self.alt_left = false;
                }
                if self.alt_right {
                    to_release.push(AltRight);
                    self.alt_right = false;
                }
                return Some((WindowsSystemShortcut::SwitchWindows, to_release));
            }
            if code == Escape && ctrl && shift && !alt && !meta {
                let mut to_release = Vec::new();
                if self.ctrl_left {
                    to_release.push(ControlLeft);
                    self.ctrl_left = false;
                }
                if self.ctrl_right {
                    to_release.push(ControlRight);
                    self.ctrl_right = false;
                }
                if self.shift_left {
                    to_release.push(ShiftLeft);
                    self.shift_left = false;
                }
                if self.shift_right {
                    to_release.push(ShiftRight);
                    self.shift_right = false;
                }
                return Some((WindowsSystemShortcut::TaskManager, to_release));
            }
        }

        None
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Platform-agnostic remote mouse/keyboard input injector.
pub trait InputInjector: Send {
    fn mouse_move(&mut self, x_norm: f32, y_norm: f32) -> Result<()>;
    fn mouse_button(&mut self, button: MouseButton, down: bool) -> Result<()>;
    fn mouse_wheel(&mut self, dx: f32, dy: f32) -> Result<()>;
    fn key_event(&mut self, code: UnifiedKeyCode, down: bool) -> Result<()>;
    fn text_input(&mut self, text: &str) -> Result<()>;

    /// Execute an ordered shortcut key combination (press in order, release in reverse order).
    /// Platform backends (notably Windows) override this for atomic `SendInput` batches and
    /// OS-native handling of security-restricted shortcuts (`Win+L`, `Alt+Tab`, `Ctrl+Shift+Esc`, etc.).
    fn send_key_combo(&mut self, keys: &[UnifiedKeyCode]) -> Result<()> {
        for &code in keys {
            self.key_event(code, true)?;
        }
        for &code in keys.iter().rev() {
            self.key_event(code, false)?;
        }
        Ok(())
    }

    /// Trigger OS Secure Attention Sequence (`Ctrl+Alt+Del`) when supported (Windows Service).
    fn send_ctrl_alt_del(&mut self) -> Result<()> {
        Ok(())
    }

    fn apply_control(&mut self, msg: &ControlMsg) -> Result<()> {
        match msg {
            ControlMsg::MouseMove { x_norm, y_norm } => {
                self.mouse_move(x_norm.clamp(0.0, 1.0), y_norm.clamp(0.0, 1.0))
            }
            ControlMsg::MouseButton { button, down } => self.mouse_button(*button, *down),
            ControlMsg::MouseWheel { dx, dy } => self.mouse_wheel(*dx, *dy),
            ControlMsg::KeyEvent { code, down } => self.key_event(*code, *down),
            ControlMsg::TextInput { text } => self.text_input(text),
            ControlMsg::SendKeyCombo { keys } => self.send_key_combo(keys),
            ControlMsg::SendCtrlAltDel => self.send_ctrl_alt_del(),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use UnifiedKeyCode::*;

    #[derive(Default)]
    struct MockInjector {
        log: Vec<(UnifiedKeyCode, bool)>,
    }

    impl InputInjector for MockInjector {
        fn mouse_move(&mut self, _x_norm: f32, _y_norm: f32) -> Result<()> {
            Ok(())
        }
        fn mouse_button(&mut self, _button: MouseButton, _down: bool) -> Result<()> {
            Ok(())
        }
        fn mouse_wheel(&mut self, _dx: f32, _dy: f32) -> Result<()> {
            Ok(())
        }
        fn key_event(&mut self, code: UnifiedKeyCode, down: bool) -> Result<()> {
            self.log.push((code, down));
            Ok(())
        }
        fn text_input(&mut self, _text: &str) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn classify_windows_shortcuts_recognizes_all_toolbar_chords() {
        assert_eq!(
            classify_windows_shortcut(&[MetaLeft]),
            Some(WindowsSystemShortcut::StartMenu)
        );
        assert_eq!(
            classify_windows_shortcut(&[MetaRight]),
            Some(WindowsSystemShortcut::StartMenu)
        );
        assert_eq!(
            classify_windows_shortcut(&[AltLeft, Tab]),
            Some(WindowsSystemShortcut::SwitchWindows)
        );
        assert_eq!(
            classify_windows_shortcut(&[MetaLeft, KeyD]),
            Some(WindowsSystemShortcut::ShowDesktop)
        );
        assert_eq!(
            classify_windows_shortcut(&[MetaLeft, KeyE]),
            Some(WindowsSystemShortcut::FileExplorer)
        );
        assert_eq!(
            classify_windows_shortcut(&[MetaLeft, KeyR]),
            Some(WindowsSystemShortcut::RunDialog)
        );
        assert_eq!(
            classify_windows_shortcut(&[MetaLeft, KeyL]),
            Some(WindowsSystemShortcut::LockScreen)
        );
        assert_eq!(
            classify_windows_shortcut(&[ControlLeft, ShiftLeft, Escape]),
            Some(WindowsSystemShortcut::TaskManager)
        );
        assert_eq!(
            classify_windows_shortcut(&[ShiftRight, ControlRight, Escape]),
            Some(WindowsSystemShortcut::TaskManager)
        );
        assert_eq!(
            classify_windows_shortcut(&[PrintScreen]),
            Some(WindowsSystemShortcut::PrintScreen)
        );

        // Generic shortcuts or invalid combos fall through to None.
        assert_eq!(classify_windows_shortcut(&[]), None);
        assert_eq!(classify_windows_shortcut(&[ControlLeft, KeyC]), None);
        assert_eq!(
            classify_windows_shortcut(&[ControlLeft, AltLeft, KeyD]),
            None
        );
        assert_eq!(
            classify_windows_shortcut(&[MetaLeft, KeyD, KeyE]),
            None
        );
    }

    #[test]
    fn stale_modifiers_exclude_active_chord_keys() {
        let stale = stale_modifier_vks_for_chord(&[MetaLeft, KeyD]);
        assert!(!stale.iter().any(|&(vk, _, _)| vk == 0x5B)); // VK_LWIN excluded
        assert!(stale.iter().any(|&(vk, scan, ext)| vk == 0xA2 && scan == 0x1D && !ext)); // VK_LCONTROL
        assert!(stale.iter().any(|&(vk, scan, ext)| vk == 0xA3 && scan == 0x1D && ext)); // VK_RCONTROL
        assert!(stale.iter().any(|&(vk, scan, ext)| vk == 0xA4 && scan == 0x38 && !ext)); // VK_LMENU
        assert!(stale.iter().any(|&(vk, scan, ext)| vk == 0x5C && scan == 0x5C && ext)); // VK_RWIN
    }

    #[test]
    fn default_send_key_combo_presses_in_order_and_releases_in_reverse() {
        let mut inj = MockInjector::default();
        inj.apply_control(&ControlMsg::SendKeyCombo {
            keys: vec![ControlLeft, ShiftLeft, Escape],
        })
        .unwrap();
        assert_eq!(
            inj.log,
            vec![
                (ControlLeft, true),
                (ShiftLeft, true),
                (Escape, true),
                (Escape, false),
                (ShiftLeft, false),
                (ControlLeft, false),
            ]
        );
    }

    #[test]
    fn held_windows_modifiers_intercept_os_blocked_raw_shortcuts() {
        let mut held = HeldWindowsModifiers::default();

        // Win+L intercepted even when running as LocalSystem.
        assert_eq!(held.on_key_event(MetaLeft, true, true), None);
        assert_eq!(
            held.on_key_event(KeyL, true, true),
            Some((WindowsSystemShortcut::LockScreen, vec![MetaLeft]))
        );
        assert!(!held.meta_left);

        // Alt+Tab intercepted for non-SYSTEM hosts, but passes through for LocalSystem.
        assert_eq!(held.on_key_event(AltLeft, true, true), None);
        assert_eq!(held.on_key_event(Tab, true, true), None);
        assert_eq!(
            held.on_key_event(Tab, true, false),
            Some((WindowsSystemShortcut::SwitchWindows, vec![AltLeft]))
        );
        assert!(!held.alt_left);

        // Ctrl+Shift+Esc intercepted for non-SYSTEM hosts.
        assert_eq!(held.on_key_event(ControlLeft, true, false), None);
        assert_eq!(held.on_key_event(ShiftLeft, true, false), None);
        assert_eq!(
            held.on_key_event(Escape, true, false),
            Some((
                WindowsSystemShortcut::TaskManager,
                vec![ControlLeft, ShiftLeft]
            ))
        );
        assert!(!held.ctrl_left);
        assert!(!held.shift_left);
    }
}
