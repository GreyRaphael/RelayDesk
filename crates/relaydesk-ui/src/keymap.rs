use nsh_core::prelude::KeyEvent;
use relaydesk_proto::UnifiedKeyCode;

/// Translate an NSH [`KeyEvent`] into RelayDesk's physical [`UnifiedKeyCode`].
/// Prefers the platform's physical DOM `event.code` (Windows scan code / GTK hardware keycode /
/// Android hardware keycode) and falls back to logical `event.key`.
pub fn map_key_event(ev: &KeyEvent) -> Option<UnifiedKeyCode> {
    if !ev.code.is_empty() {
        if let Some(k) = map_dom_code(ev.code.as_ref()) {
            return Some(k);
        }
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
    }
}
