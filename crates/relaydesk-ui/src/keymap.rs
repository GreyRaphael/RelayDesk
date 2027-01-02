use nsh_core::prelude::KeyEvent;
use relaydesk_proto::UnifiedKeyCode;

/// Translate an NSH [`KeyEvent`] into RelayDesk's physical [`UnifiedKeyCode`].
///
/// Input-method policy:
/// - **Desktop (PC, `is_mobile == false`)**: Uses the **remote OS's input method**. Always
///   forwards the physical DOM `event.code` (hardware scancode on Windows/Linux/macOS), even
///   when the local OS left its own IME active (`is_composing == true` / `VK_PROCESSKEY`),
///   so keystrokes pass cleanly into the remote desktop's IME without drops. Only falls back
///   to logical `event.key` when not composing.
/// - **Mobile (`is_mobile == true`)**: Uses the **client-side (Android) input method** via
///   `mobile_ime_bar` (`ControlMsg::TextInput`), so composing key events are skipped here
///   while non-composing hardware keys still forward cleanly.
pub fn map_key_event_for_platform(ev: &KeyEvent, is_mobile: bool) -> Option<UnifiedKeyCode> {
    if is_mobile && ev.is_composing {
        return None;
    }
    if !ev.code.is_empty()
        && let Some(k) = map_dom_code(ev.code.as_ref()) {
            return Some(k);
        }
    if ev.is_composing {
        return None;
    }
    map_logical_key(ev.key.as_ref())
}

pub fn map_dom_code(code: &str) -> Option<UnifiedKeyCode> {
    use UnifiedKeyCode::*;
    Some(match code {
        "KeyA" => KeyA,
        "KeyB" => KeyB,
        "KeyC" => KeyC,
        "KeyD" => KeyD,
        "KeyE" => KeyE,
        "KeyF" => KeyF,
        "KeyG" => KeyG,
        "KeyH" => KeyH,
        "KeyI" => KeyI,
        "KeyJ" => KeyJ,
        "KeyK" => KeyK,
        "KeyL" => KeyL,
        "KeyM" => KeyM,
        "KeyN" => KeyN,
        "KeyO" => KeyO,
        "KeyP" => KeyP,
        "KeyQ" => KeyQ,
        "KeyR" => KeyR,
        "KeyS" => KeyS,
        "KeyT" => KeyT,
        "KeyU" => KeyU,
        "KeyV" => KeyV,
        "KeyW" => KeyW,
        "KeyX" => KeyX,
        "KeyY" => KeyY,
        "KeyZ" => KeyZ,

        "Digit0" => Digit0,
        "Digit1" => Digit1,
        "Digit2" => Digit2,
        "Digit3" => Digit3,
        "Digit4" => Digit4,
        "Digit5" => Digit5,
        "Digit6" => Digit6,
        "Digit7" => Digit7,
        "Digit8" => Digit8,
        "Digit9" => Digit9,

        "Enter" => Enter,
        "NumpadEnter" => NumpadEnter,
        "Escape" => Escape,
        "Backspace" => Backspace,
        "Tab" => Tab,
        "Space" => Space,
        "Minus" => Minus,
        "Equal" => Equal,
        "BracketLeft" => BracketLeft,
        "BracketRight" => BracketRight,
        "Backslash" => Backslash,
        "Semicolon" => Semicolon,
        "Quote" => Quote,
        "Backquote" => Backquote,
        "Comma" => Comma,
        "Period" => Period,
        "Slash" => Slash,
        "CapsLock" => CapsLock,

        "F1" => F1,
        "F2" => F2,
        "F3" => F3,
        "F4" => F4,
        "F5" => F5,
        "F6" => F6,
        "F7" => F7,
        "F8" => F8,
        "F9" => F9,
        "F10" => F10,
        "F11" => F11,
        "F12" => F12,

        "PrintScreen" => PrintScreen,
        "ScrollLock" => ScrollLock,
        "Pause" => Pause,
        "Insert" => Insert,
        "Home" => Home,
        "PageUp" => PageUp,
        "Delete" => Delete,
        "End" => End,
        "PageDown" => PageDown,
        "ArrowRight" => ArrowRight,
        "ArrowLeft" => ArrowLeft,
        "ArrowDown" => ArrowDown,
        "ArrowUp" => ArrowUp,

        "NumLock" => NumLock,
        "NumpadDivide" => NumpadDivide,
        "NumpadMultiply" => NumpadMultiply,
        "NumpadSubtract" => NumpadSubtract,
        "NumpadAdd" => NumpadAdd,
        "Numpad0" => Numpad0,
        "Numpad1" => Numpad1,
        "Numpad2" => Numpad2,
        "Numpad3" => Numpad3,
        "Numpad4" => Numpad4,
        "Numpad5" => Numpad5,
        "Numpad6" => Numpad6,
        "Numpad7" => Numpad7,
        "Numpad8" => Numpad8,
        "Numpad9" => Numpad9,
        "NumpadDecimal" => NumpadDecimal,

        "ControlLeft" => ControlLeft,
        "ShiftLeft" => ShiftLeft,
        "AltLeft" => AltLeft,
        "MetaLeft" => MetaLeft,
        "ControlRight" => ControlRight,
        "ShiftRight" => ShiftRight,
        "AltRight" => AltRight,
        "MetaRight" => MetaRight,
        "ContextMenu" => ContextMenu,
        _ => return None,
    })
}

pub fn map_logical_key(key: &str) -> Option<UnifiedKeyCode> {
    use UnifiedKeyCode::*;
    if key.len() == 1 {
        let ch = key.as_bytes()[0];
        return Some(match ch.to_ascii_lowercase() {
            b'a' => KeyA,
            b'b' => KeyB,
            b'c' => KeyC,
            b'd' => KeyD,
            b'e' => KeyE,
            b'f' => KeyF,
            b'g' => KeyG,
            b'h' => KeyH,
            b'i' => KeyI,
            b'j' => KeyJ,
            b'k' => KeyK,
            b'l' => KeyL,
            b'm' => KeyM,
            b'n' => KeyN,
            b'o' => KeyO,
            b'p' => KeyP,
            b'q' => KeyQ,
            b'r' => KeyR,
            b's' => KeyS,
            b't' => KeyT,
            b'u' => KeyU,
            b'v' => KeyV,
            b'w' => KeyW,
            b'x' => KeyX,
            b'y' => KeyY,
            b'z' => KeyZ,
            b'0' | b')' => Digit0,
            b'1' | b'!' => Digit1,
            b'2' | b'@' => Digit2,
            b'3' | b'#' => Digit3,
            b'4' | b'$' => Digit4,
            b'5' | b'%' => Digit5,
            b'6' | b'^' => Digit6,
            b'7' | b'&' => Digit7,
            b'8' | b'*' => Digit8,
            b'9' | b'(' => Digit9,
            b' ' => Space,
            b'-' | b'_' => Minus,
            b'=' | b'+' => Equal,
            b'[' | b'{' => BracketLeft,
            b']' | b'}' => BracketRight,
            b'\\' | b'|' => Backslash,
            b';' | b':' => Semicolon,
            b'\'' | b'"' => Quote,
            b'`' | b'~' => Backquote,
            b',' | b'<' => Comma,
            b'.' | b'>' => Period,
            b'/' | b'?' => Slash,
            _ => return None,
        });
    }
    Some(match key {
        "Enter" => Enter,
        "Escape" => Escape,
        "Backspace" => Backspace,
        "Tab" => Tab,
        " " | "Spacebar" => Space,
        "CapsLock" => CapsLock,
        "F1" => F1,
        "F2" => F2,
        "F3" => F3,
        "F4" => F4,
        "F5" => F5,
        "F6" => F6,
        "F7" => F7,
        "F8" => F8,
        "F9" => F9,
        "F10" => F10,
        "F11" => F11,
        "F12" => F12,
        "PrintScreen" => PrintScreen,
        "ScrollLock" => ScrollLock,
        "Pause" | "Cancel" => Pause,
        "Insert" => Insert,
        "Home" => Home,
        "PageUp" => PageUp,
        "Delete" => Delete,
        "End" => End,
        "PageDown" => PageDown,
        "ArrowRight" => ArrowRight,
        "ArrowLeft" => ArrowLeft,
        "ArrowDown" => ArrowDown,
        "ArrowUp" => ArrowUp,
        "Control" => ControlLeft,
        "Shift" => ShiftLeft,
        "Alt" => AltLeft,
        "Meta" | "OS" | "Super" => MetaLeft,
        "ContextMenu" => ContextMenu,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_physical_dom_codes_and_logical_fallback() {
        assert_eq!(map_dom_code("KeyA"), Some(UnifiedKeyCode::KeyA));
        assert_eq!(map_dom_code("PrintScreen"), Some(UnifiedKeyCode::PrintScreen));
        assert_eq!(map_dom_code("ControlRight"), Some(UnifiedKeyCode::ControlRight));
        assert_eq!(map_dom_code("NumpadEnter"), Some(UnifiedKeyCode::NumpadEnter));
        assert_eq!(map_logical_key("Enter"), Some(UnifiedKeyCode::Enter));
        assert_eq!(map_logical_key("A"), Some(UnifiedKeyCode::KeyA));
        assert_eq!(map_logical_key("ArrowUp"), Some(UnifiedKeyCode::ArrowUp));
        assert_eq!(map_logical_key("Cancel"), Some(UnifiedKeyCode::Pause));
    }

    #[test]
    fn desktop_uses_remote_ime_and_mobile_uses_client_ime() {
        // Simulated Windows VK_PROCESSKEY when local PC has Chinese IME turned on:
        // hardware DOM code is still "KeyN", while key is "Process" and is_composing is true.
        let mut ev = KeyEvent::default();
        ev.code = "KeyN".into();
        ev.key = "Process".into();
        ev.is_composing = true;

        // Desktop MUST forward physical KeyN so remote OS's IME receives it cleanly.
        assert_eq!(
            map_key_event_for_platform(&ev, false),
            Some(UnifiedKeyCode::KeyN)
        );
        // Mobile skips composing key events because Android client IME sends text via TextInput.
        assert_eq!(map_key_event_for_platform(&ev, true), None);

        // Composing event without a physical DOM code must never fabricate a logical key on desktop.
        let mut synthetic = KeyEvent::default();
        synthetic.key = "a".into();
        synthetic.is_composing = true;
        assert_eq!(map_key_event_for_platform(&synthetic, false), None);
    }
}
