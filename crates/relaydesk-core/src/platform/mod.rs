#[cfg(target_os = "linux")]
pub mod wayland;
#[cfg(target_os = "windows")]
pub mod windows;
#[cfg(target_os = "windows")]
pub mod windows_service;

use crate::capture::ScreenCapturer;
use crate::host::HostBackendFactory;
use crate::input::InputInjector;
use anyhow::Result;
use relaydesk_proto::MouseButton;
use std::sync::{Arc, Mutex};

/// Normalize a `[0.0, 1.0]` coordinate to Windows `SendInput` absolute space `0..=65535`.
pub fn norm_to_win32_abs(v: f32) -> i32 {
    (v.clamp(0.0, 1.0) * 65535.0).round() as i32
}

/// Map `MouseButton` to Linux `evdev` button code (`linux/input-event-codes.h`),
/// used by Wayland `org.freedesktop.portal.RemoteDesktop.NotifyPointerButton`.
pub const fn mouse_button_to_linux_evdev(button: MouseButton) -> i32 {
    match button {
        MouseButton::Left => 0x110,    // BTN_LEFT
        MouseButton::Right => 0x111,   // BTN_RIGHT
        MouseButton::Middle => 0x112,  // BTN_MIDDLE
        MouseButton::Back => 0x113,    // BTN_SIDE
        MouseButton::Forward => 0x114, // BTN_EXTRA
    }
}

/// Callback invoked when Wayland Portal returns a fresh `restore_token` to persist.
pub type RestoreTokenCallback = Arc<dyn Fn(String) + Send + Sync>;

/// Native platform backend factory selecting:
/// - Windows 10+: DXGI Desktop Duplication + Win32 `SendInput`
/// - Linux: Wayland `xdg-desktop-portal` (`RemoteDesktop` + `ScreenCast`) + PipeWire
pub struct PlatformHostBackendFactory {
    #[cfg(target_os = "linux")]
    rt: tokio::runtime::Handle,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    wayland_restore_token: Arc<Mutex<Option<String>>>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    on_restore_token: Option<RestoreTokenCallback>,
}

impl PlatformHostBackendFactory {
    pub fn new(
        #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
        rt: tokio::runtime::Handle,
        initial_wayland_restore_token: Option<String>,
        on_restore_token: Option<RestoreTokenCallback>,
    ) -> Self {
        Self {
            #[cfg(target_os = "linux")]
            rt,
            wayland_restore_token: Arc::new(Mutex::new(initial_wayland_restore_token)),
            on_restore_token,
        }
    }
}

impl HostBackendFactory for PlatformHostBackendFactory {
    fn create_session_io(&self) -> Result<(Box<dyn ScreenCapturer>, Box<dyn InputInjector>)> {
        #[cfg(target_os = "windows")]
        {
            let capturer = windows::WindowsDxgiCapturer::new()?;
            let injector = windows::WindowsInputInjector::new();
            Ok((Box::new(capturer), Box::new(injector)))
        }
        #[cfg(target_os = "linux")]
        {
            let saved = self
                .wayland_restore_token
                .lock()
                .ok()
                .and_then(|g| g.clone());
            let (capturer, injector, new_token) =
                wayland::open_wayland_host_session(self.rt.clone(), saved)?;
            if let Some(tok) = new_token {
                if let Ok(mut g) = self.wayland_restore_token.lock() {
                    *g = Some(tok.clone());
                }
                if let Some(cb) = &self.on_restore_token {
                    cb(tok);
                }
            }
            Ok((Box::new(capturer), Box::new(injector)))
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        {
            anyhow::bail!("host capture/input is only implemented for Windows and Linux Wayland")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coord_and_button_mappings_are_clamped_and_exact() {
        assert_eq!(norm_to_win32_abs(-0.5), 0);
        assert_eq!(norm_to_win32_abs(0.0), 0);
        assert_eq!(norm_to_win32_abs(0.5), 32768);
        assert_eq!(norm_to_win32_abs(1.5), 65535);

        assert_eq!(mouse_button_to_linux_evdev(MouseButton::Left), 0x110);
        assert_eq!(mouse_button_to_linux_evdev(MouseButton::Right), 0x111);
        assert_eq!(mouse_button_to_linux_evdev(MouseButton::Middle), 0x112);
    }
}
