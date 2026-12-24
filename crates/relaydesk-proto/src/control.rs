use crate::key::UnifiedKeyCode;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlMsg {
    SessionHello {
        protocol_version: u8,
        width: u32,
        height: u32,
        hostname: String,
        os: String,
    },
    /// Normalized screen coordinates in [0.0, 1.0].
    MouseMove {
        x_norm: f32,
        y_norm: f32,
    },
    MouseButton {
        button: MouseButton,
        down: bool,
    },
    /// Scroll delta in logical scroll lines/notches (positive dy = scroll up).
    MouseWheel {
        dx: f32,
        dy: f32,
    },
    KeyEvent {
        code: UnifiedKeyCode,
        down: bool,
    },
    /// Optional Unicode text fallback (e.g. for IME commits).
    TextInput {
        text: String,
    },
    ClipboardText {
        text: String,
    },
    /// Trigger Windows Secure Attention Sequence (Ctrl+Alt+Del) to unlock lock screen.
    SendCtrlAltDel,
    RequestKeyframe,
    SetQuality {
        bitrate_bps: u32,
        max_fps: u8,
    },
    Ping(u64),
    Pong(u64),
}
