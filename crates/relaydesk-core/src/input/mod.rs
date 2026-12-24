use anyhow::Result;
use relaydesk_proto::{ControlMsg, MouseButton, UnifiedKeyCode};

/// Platform-agnostic remote mouse/keyboard input injector.
pub trait InputInjector: Send {
    fn mouse_move(&mut self, x_norm: f32, y_norm: f32) -> Result<()>;
    fn mouse_button(&mut self, button: MouseButton, down: bool) -> Result<()>;
    fn mouse_wheel(&mut self, dx: f32, dy: f32) -> Result<()>;
    fn key_event(&mut self, code: UnifiedKeyCode, down: bool) -> Result<()>;
    fn text_input(&mut self, text: &str) -> Result<()>;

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
            ControlMsg::SendCtrlAltDel => self.send_ctrl_alt_del(),
            _ => Ok(()),
        }
    }
}
