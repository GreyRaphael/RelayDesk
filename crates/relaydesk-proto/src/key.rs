use serde::{Deserialize, Serialize};

/// Cross-platform hardware-oriented key code table.
/// Maps cleanly to Windows Virtual-Key (+ extended flag) and Linux evdev keycodes
/// (required by Wayland org.freedesktop.portal.RemoteDesktop.NotifyKeyboardKeycode).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u16)]
pub enum UnifiedKeyCode {
    Escape,
    F1,
    F2,
    F3,
    F4,
    F5,
    F6,
    F7,
    F8,
    F9,
    F10,
    F11,
    F12,
    PrintScreen,
    ScrollLock,
    Pause,

    Backquote,
    Digit1,
    Digit2,
    Digit3,
    Digit4,
    Digit5,
    Digit6,
    Digit7,
    Digit8,
    Digit9,
    Digit0,
    Minus,
    Equal,
    Backspace,

    Tab,
    KeyQ,
    KeyW,
    KeyE,
    KeyR,
    KeyT,
    KeyY,
    KeyU,
    KeyI,
    KeyO,
    KeyP,
    BracketLeft,
    BracketRight,
    Backslash,

    CapsLock,
    KeyA,
    KeyS,
    KeyD,
    KeyF,
    KeyG,
    KeyH,
    KeyJ,
    KeyK,
    KeyL,
    Semicolon,
    Quote,
    Enter,

    ShiftLeft,
    KeyZ,
    KeyX,
    KeyC,
    KeyV,
    KeyB,
    KeyN,
    KeyM,
    Comma,
    Period,
    Slash,
    ShiftRight,

    ControlLeft,
    MetaLeft,
    AltLeft,
    Space,
    AltRight,
    MetaRight,
    ContextMenu,
    ControlRight,

    Insert,
    Delete,
    Home,
    End,
    PageUp,
    PageDown,

    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,

    NumLock,
    NumpadDivide,
    NumpadMultiply,
    NumpadSubtract,
    NumpadAdd,
    NumpadEnter,
    NumpadDecimal,
    Numpad0,
    Numpad1,
    Numpad2,
    Numpad3,
    Numpad4,
    Numpad5,
    Numpad6,
    Numpad7,
    Numpad8,
    Numpad9,
}

impl UnifiedKeyCode {
    /// Returns `(win32_vk, is_extended)` for `SendInput`.
    /// Navigation, right Ctrl/Alt, Windows/Menu, and numpad Enter/Divide require
    /// `KEYEVENTF_EXTENDEDKEY` so Windows apps and VM consoles handle them accurately.
    pub const fn to_windows_vk(self) -> (u16, bool) {
        use UnifiedKeyCode::*;
        match self {
            Escape => (0x1B, false),
            F1 => (0x70, false),
            F2 => (0x71, false),
            F3 => (0x72, false),
            F4 => (0x73, false),
            F5 => (0x74, false),
            F6 => (0x75, false),
            F7 => (0x76, false),
            F8 => (0x77, false),
            F9 => (0x78, false),
            F10 => (0x79, false),
            F11 => (0x7A, false),
            F12 => (0x7B, false),
            PrintScreen => (0x2C, true),
            ScrollLock => (0x91, false),
            Pause => (0x13, false),

            Backquote => (0xC0, false),
            Digit1 => (0x31, false),
            Digit2 => (0x32, false),
            Digit3 => (0x33, false),
            Digit4 => (0x34, false),
            Digit5 => (0x35, false),
            Digit6 => (0x36, false),
            Digit7 => (0x37, false),
            Digit8 => (0x38, false),
            Digit9 => (0x39, false),
            Digit0 => (0x30, false),
            Minus => (0xBD, false),
            Equal => (0xBB, false),
            Backspace => (0x08, false),

            Tab => (0x09, false),
            KeyQ => (0x51, false),
            KeyW => (0x57, false),
            KeyE => (0x45, false),
            KeyR => (0x52, false),
            KeyT => (0x54, false),
            KeyY => (0x59, false),
            KeyU => (0x55, false),
            KeyI => (0x49, false),
            KeyO => (0x4F, false),
            KeyP => (0x50, false),
            BracketLeft => (0xDB, false),
            BracketRight => (0xDD, false),
            Backslash => (0xDC, false),

            CapsLock => (0x14, false),
            KeyA => (0x41, false),
            KeyS => (0x53, false),
            KeyD => (0x44, false),
            KeyF => (0x46, false),
            KeyG => (0x47, false),
            KeyH => (0x48, false),
            KeyJ => (0x4A, false),
            KeyK => (0x4B, false),
            KeyL => (0x4C, false),
            Semicolon => (0xBA, false),
            Quote => (0xDE, false),
            Enter => (0x0D, false),

            ShiftLeft => (0xA0, false),
            KeyZ => (0x5A, false),
            KeyX => (0x58, false),
            KeyC => (0x43, false),
            KeyV => (0x56, false),
            KeyB => (0x42, false),
            KeyN => (0x4E, false),
            KeyM => (0x4D, false),
            Comma => (0xBC, false),
            Period => (0xBE, false),
            Slash => (0xBF, false),
            ShiftRight => (0xA1, false),

            ControlLeft => (0xA2, false),
            MetaLeft => (0x5B, true),
            AltLeft => (0xA4, false),
            Space => (0x20, false),
            AltRight => (0xA5, true),
            MetaRight => (0x5C, true),
            ContextMenu => (0x5D, true),
            ControlRight => (0xA3, true),

            Insert => (0x2D, true),
            Delete => (0x2E, true),
            Home => (0x24, true),
            End => (0x23, true),
            PageUp => (0x21, true),
            PageDown => (0x22, true),

            ArrowUp => (0x26, true),
            ArrowDown => (0x28, true),
            ArrowLeft => (0x25, true),
            ArrowRight => (0x27, true),

            NumLock => (0x90, true),
            NumpadDivide => (0x6F, true),
            NumpadMultiply => (0x6A, false),
            NumpadSubtract => (0x6D, false),
            NumpadAdd => (0x6B, false),
            NumpadEnter => (0x0D, true),
            NumpadDecimal => (0x6E, false),
            Numpad0 => (0x60, false),
            Numpad1 => (0x61, false),
            Numpad2 => (0x62, false),
            Numpad3 => (0x63, false),
            Numpad4 => (0x64, false),
            Numpad5 => (0x65, false),
            Numpad6 => (0x66, false),
            Numpad7 => (0x67, false),
            Numpad8 => (0x68, false),
            Numpad9 => (0x69, false),
        }
    }

    /// Returns the IBM PS/2 Set-1 hardware scan code (low byte, without `0xE0` prefix;
    /// pair with `to_windows_vk().1` for `KEYEVENTF_EXTENDEDKEY`).
    /// Used as a reliable fallback when `MapVirtualKeyExW` returns 0 (left/right modifiers
    /// or extended keys on some layouts) or returns `0x54` (SysRq) for `PrintScreen` instead
    /// of the standard `0x37` (`E0 37`) scan code.
    pub const fn to_windows_scancode(self) -> u16 {
        use UnifiedKeyCode::*;
        match self {
            Escape => 0x01,
            Digit1 => 0x02,
            Digit2 => 0x03,
            Digit3 => 0x04,
            Digit4 => 0x05,
            Digit5 => 0x06,
            Digit6 => 0x07,
            Digit7 => 0x08,
            Digit8 => 0x09,
            Digit9 => 0x0A,
            Digit0 => 0x0B,
            Minus => 0x0C,
            Equal => 0x0D,
            Backspace => 0x0E,

            Tab => 0x0F,
            KeyQ => 0x10,
            KeyW => 0x11,
            KeyE => 0x12,
            KeyR => 0x13,
            KeyT => 0x14,
            KeyY => 0x15,
            KeyU => 0x16,
            KeyI => 0x17,
            KeyO => 0x18,
            KeyP => 0x19,
            BracketLeft => 0x1A,
            BracketRight => 0x1B,
            Enter | NumpadEnter => 0x1C,
            ControlLeft | ControlRight => 0x1D,

            KeyA => 0x1E,
            KeyS => 0x1F,
            KeyD => 0x20,
            KeyF => 0x21,
            KeyG => 0x22,
            KeyH => 0x23,
            KeyJ => 0x24,
            KeyK => 0x25,
            KeyL => 0x26,
            Semicolon => 0x27,
            Quote => 0x28,
            Backquote => 0x29,
            ShiftLeft => 0x2A,
            Backslash => 0x2B,

            KeyZ => 0x2C,
            KeyX => 0x2D,
            KeyC => 0x2E,
            KeyV => 0x2F,
            KeyB => 0x30,
            KeyN => 0x31,
            KeyM => 0x32,
            Comma => 0x33,
            Period => 0x34,
            Slash | NumpadDivide => 0x35,
            ShiftRight => 0x36,
            NumpadMultiply | PrintScreen => 0x37,
            AltLeft | AltRight => 0x38,
            Space => 0x39,
            CapsLock => 0x3A,

            F1 => 0x3B,
            F2 => 0x3C,
            F3 => 0x3D,
            F4 => 0x3E,
            F5 => 0x3F,
            F6 => 0x40,
            F7 => 0x41,
            F8 => 0x42,
            F9 => 0x43,
            F10 => 0x44,
            NumLock | Pause => 0x45,
            ScrollLock => 0x46,

            Numpad7 | Home => 0x47,
            Numpad8 | ArrowUp => 0x48,
            Numpad9 | PageUp => 0x49,
            NumpadSubtract => 0x4A,
            Numpad4 | ArrowLeft => 0x4B,
            Numpad5 => 0x4C,
            Numpad6 | ArrowRight => 0x4D,
            NumpadAdd => 0x4E,
            Numpad1 | End => 0x4F,
            Numpad2 | ArrowDown => 0x50,
            Numpad3 | PageDown => 0x51,
            Numpad0 | Insert => 0x52,
            NumpadDecimal | Delete => 0x53,

            F11 => 0x57,
            F12 => 0x58,

            MetaLeft => 0x5B,
            MetaRight => 0x5C,
            ContextMenu => 0x5D,
        }
    }

    /// Returns Linux `evdev` keycode (`linux/input-event-codes.h`), used by
    /// Wayland `org.freedesktop.portal.RemoteDesktop.NotifyKeyboardKeycode`.
    pub const fn to_linux_evdev(self) -> i32 {
        use UnifiedKeyCode::*;
        match self {
            Escape => 1,
            Digit1 => 2,
            Digit2 => 3,
            Digit3 => 4,
            Digit4 => 5,
            Digit5 => 6,
            Digit6 => 7,
            Digit7 => 8,
            Digit8 => 9,
            Digit9 => 10,
            Digit0 => 11,
            Minus => 12,
            Equal => 13,
            Backspace => 14,
            Tab => 15,
            KeyQ => 16,
            KeyW => 17,
            KeyE => 18,
            KeyR => 19,
            KeyT => 20,
            KeyY => 21,
            KeyU => 22,
            KeyI => 23,
            KeyO => 24,
            KeyP => 25,
            BracketLeft => 26,
            BracketRight => 27,
            Enter => 28,
            ControlLeft => 29,
            KeyA => 30,
            KeyS => 31,
            KeyD => 32,
            KeyF => 33,
            KeyG => 34,
            KeyH => 35,
            KeyJ => 36,
            KeyK => 37,
            KeyL => 38,
            Semicolon => 39,
            Quote => 40,
            Backquote => 41,
            ShiftLeft => 42,
            Backslash => 43,
            KeyZ => 44,
            KeyX => 45,
            KeyC => 46,
            KeyV => 47,
            KeyB => 48,
            KeyN => 49,
            KeyM => 50,
            Comma => 51,
            Period => 52,
            Slash => 53,
            ShiftRight => 54,
            NumpadMultiply => 55,
            AltLeft => 56,
            Space => 57,
            CapsLock => 58,
            F1 => 59,
            F2 => 60,
            F3 => 61,
            F4 => 62,
            F5 => 63,
            F6 => 64,
            F7 => 65,
            F8 => 66,
            F9 => 67,
            F10 => 68,
            NumLock => 69,
            ScrollLock => 70,
            Numpad7 => 71,
            Numpad8 => 72,
            Numpad9 => 73,
            NumpadSubtract => 74,
            Numpad4 => 75,
            Numpad5 => 76,
            Numpad6 => 77,
            NumpadAdd => 78,
            Numpad1 => 79,
            Numpad2 => 80,
            Numpad3 => 81,
            Numpad0 => 82,
            NumpadDecimal => 83,
            F11 => 87,
            F12 => 88,
            NumpadEnter => 96,
            ControlRight => 97,
            NumpadDivide => 98,
            PrintScreen => 99,
            AltRight => 100,
            Home => 102,
            ArrowUp => 103,
            PageUp => 104,
            ArrowLeft => 105,
            ArrowRight => 106,
            End => 107,
            ArrowDown => 108,
            PageDown => 109,
            Insert => 110,
            Delete => 111,
            Pause => 119,
            MetaLeft => 125,
            MetaRight => 126,
            ContextMenu => 127,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_key_mappings() {
        assert_eq!(UnifiedKeyCode::Enter.to_windows_vk(), (0x0D, false));
        assert_eq!(UnifiedKeyCode::Enter.to_linux_evdev(), 28);
        assert_eq!(UnifiedKeyCode::ArrowUp.to_windows_vk(), (0x26, true));
        assert_eq!(UnifiedKeyCode::ArrowUp.to_linux_evdev(), 103);
        assert_eq!(UnifiedKeyCode::KeyA.to_windows_vk(), (0x41, false));
        assert_eq!(UnifiedKeyCode::KeyA.to_linux_evdev(), 30);
    }

    #[test]
    fn verify_windows_shortcut_scancodes() {
        use UnifiedKeyCode::*;
        assert_eq!(MetaLeft.to_windows_vk(), (0x5B, true));
        assert_eq!(MetaLeft.to_windows_scancode(), 0x5B);
        assert_eq!(MetaRight.to_windows_vk(), (0x5C, true));
        assert_eq!(MetaRight.to_windows_scancode(), 0x5C);
        assert_eq!(AltLeft.to_windows_vk(), (0xA4, false));
        assert_eq!(AltLeft.to_windows_scancode(), 0x38);
        assert_eq!(AltRight.to_windows_vk(), (0xA5, true));
        assert_eq!(AltRight.to_windows_scancode(), 0x38);
        assert_eq!(ControlLeft.to_windows_vk(), (0xA2, false));
        assert_eq!(ControlLeft.to_windows_scancode(), 0x1D);
        assert_eq!(ControlRight.to_windows_vk(), (0xA3, true));
        assert_eq!(ControlRight.to_windows_scancode(), 0x1D);
        assert_eq!(ShiftLeft.to_windows_vk(), (0xA0, false));
        assert_eq!(ShiftLeft.to_windows_scancode(), 0x2A);
        assert_eq!(ShiftRight.to_windows_vk(), (0xA1, false));
        assert_eq!(ShiftRight.to_windows_scancode(), 0x36);
        assert_eq!(Tab.to_windows_scancode(), 0x0F);
        assert_eq!(Escape.to_windows_scancode(), 0x01);
        // PrintScreen must map to hardware Set-1 0x37 (E0 37), NOT 0x54 (SysRq).
        assert_eq!(PrintScreen.to_windows_vk(), (0x2C, true));
        assert_eq!(PrintScreen.to_windows_scancode(), 0x37);
        assert_eq!(KeyD.to_windows_scancode(), 0x20);
        assert_eq!(KeyE.to_windows_scancode(), 0x12);
        assert_eq!(KeyR.to_windows_scancode(), 0x13);
        assert_eq!(KeyL.to_windows_scancode(), 0x26);
        assert_eq!(Delete.to_windows_scancode(), 0x53);
    }
}
