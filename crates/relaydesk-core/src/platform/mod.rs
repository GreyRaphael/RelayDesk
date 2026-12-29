pub mod privacy;
#[cfg(target_os = "linux")]
pub mod wayland;
#[cfg(target_os = "linux")]
pub mod x11;
#[cfg(target_os = "windows")]
pub mod windows;
#[cfg(target_os = "windows")]
pub mod windows_service;
#[cfg(target_os = "windows")]
pub mod windows_vdd;

use crate::capture::ScreenCapturer;
use crate::host::HostBackendFactory;
use crate::input::InputInjector;
use anyhow::Result;
use relaydesk_proto::MouseButton;
use std::sync::{Arc, Mutex};

/// Rectangle in OS virtual desktop pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl MonitorRect {
    pub fn width(self) -> i32 {
        (self.right - self.left).max(1)
    }

    pub fn height(self) -> i32 {
        (self.bottom - self.top).max(1)
    }
}

/// Normalize a `[0.0, 1.0]` coordinate to Windows `SendInput` absolute space `0..=65535`.
pub fn norm_to_win32_abs(v: f32) -> i32 {
    (v.clamp(0.0, 1.0) * 65535.0).round() as i32
}

/// Map normalized `[0.0, 1.0]` coordinates on `mon` into Windows virtual desktop
/// absolute `SendInput` space `0..=65535` (used with `MOUSEEVENTF_VIRTUALDESK`).
pub fn monitor_norm_to_virtual_abs(
    x_norm: f32,
    y_norm: f32,
    mon: MonitorRect,
    virtual_desk: MonitorRect,
) -> (i32, i32) {
    let vw = virtual_desk.width();
    let vh = virtual_desk.height();
    let px = mon.left as f64 + (x_norm.clamp(0.0, 1.0) as f64) * ((mon.width() - 1).max(0) as f64);
    let py = mon.top as f64 + (y_norm.clamp(0.0, 1.0) as f64) * ((mon.height() - 1).max(0) as f64);
    let vx_norm = if vw > 1 {
        ((px - virtual_desk.left as f64) / ((vw - 1) as f64)).clamp(0.0, 1.0)
    } else {
        x_norm.clamp(0.0, 1.0) as f64
    };
    let vy_norm = if vh > 1 {
        ((py - virtual_desk.top as f64) / ((vh - 1) as f64)).clamp(0.0, 1.0)
    } else {
        y_norm.clamp(0.0, 1.0) as f64
    };
    (
        (vx_norm * 65535.0).round() as i32,
        (vy_norm * 65535.0).round() as i32,
    )
}

pub const DXGI_POINTER_MONOCHROME: u32 = 1;
pub const DXGI_POINTER_COLOR: u32 = 2;
pub const DXGI_POINTER_MASKED_COLOR: u32 = 4;

/// Convert raw DXGI `GetFramePointerShape` pixel data into tightly-packed BGRA pixels
/// ready for software cursor texture overlay rendering.
/// Returns `(out_width, out_height, bgra_bytes)`.
pub fn convert_dxgi_pointer_to_bgra(
    shape_type: u32,
    width: u32,
    height: u32,
    pitch: u32,
    raw: &[u8],
) -> Option<(u32, u32, Vec<u8>)> {
    if width == 0 || height == 0 || pitch == 0 {
        return None;
    }
    let w = width as usize;
    let p = pitch as usize;

    match shape_type {
        DXGI_POINTER_MONOCHROME => {
            // DXGI monochrome cursor encodes AND mask in the top half and XOR mask in the bottom half.
            let h = (height / 2) as usize;
            if h == 0 || raw.len() < p * h * 2 {
                return None;
            }
            let mut bgra = vec![0u8; w * h * 4];
            let mut xor_only = vec![false; w * h];
            for y in 0..h {
                let and_row = &raw[y * p..y * p + p];
                let xor_row = &raw[(y + h) * p..(y + h) * p + p];
                for x in 0..w {
                    let byte_idx = x / 8;
                    if byte_idx >= p {
                        continue;
                    }
                    let mask = 0x80u8 >> (x % 8);
                    let and_bit = (and_row[byte_idx] & mask) != 0;
                    let xor_bit = (xor_row[byte_idx] & mask) != 0;
                    let dst = (y * w + x) * 4;
                    match (and_bit, xor_bit) {
                        (false, false) => {
                            // Opaque black
                            bgra[dst..dst + 4].copy_from_slice(&[0, 0, 0, 255]);
                        }
                        (false, true) => {
                            // Opaque white
                            bgra[dst..dst + 4].copy_from_slice(&[255, 255, 255, 255]);
                        }
                        (true, false) => {
                            // Transparent
                        }
                        (true, true) => {
                            // Inverted pixel (e.g. text I-beam): draw crisp dark stroke and mark for halo.
                            bgra[dst..dst + 4].copy_from_slice(&[20, 20, 20, 255]);
                            xor_only[y * w + x] = true;
                        }
                    }
                }
            }
            // Add a 1px white outline on transparent neighbors of XOR pixels so I-beams
            // stay clearly visible over dark terminals as well as white editors.
            for y in 0..h {
                for x in 0..w {
                    if !xor_only[y * w + x] {
                        continue;
                    }
                    for (dy, dx) in [(-1i32, 0i32), (1, 0), (0, -1), (0, 1)] {
                        let ny = y as i32 + dy;
                        let nx = x as i32 + dx;
                        if ny >= 0 && ny < h as i32 && nx >= 0 && nx < w as i32 {
                            let idx = (ny as usize * w + nx as usize) * 4;
                            if bgra[idx + 3] == 0 {
                                bgra[idx..idx + 4].copy_from_slice(&[255, 255, 255, 220]);
                            }
                        }
                    }
                }
            }
            Some((width, h as u32, bgra))
        }
        DXGI_POINTER_COLOR => {
            let h = height as usize;
            let row_bytes = w * 4;
            if p < row_bytes || raw.len() < p * h {
                return None;
            }
            let mut bgra = vec![0u8; row_bytes * h];
            for y in 0..h {
                bgra[y * row_bytes..(y + 1) * row_bytes]
                    .copy_from_slice(&raw[y * p..y * p + row_bytes]);
            }
            Some((width, height, bgra))
        }
        DXGI_POINTER_MASKED_COLOR => {
            let h = height as usize;
            let row_bytes = w * 4;
            if p < row_bytes || raw.len() < p * h {
                return None;
            }
            let mut bgra = vec![0u8; row_bytes * h];
            for y in 0..h {
                let src_row = &raw[y * p..y * p + row_bytes];
                let dst_row = &mut bgra[y * row_bytes..(y + 1) * row_bytes];
                for x in 0..w {
                    let i = x * 4;
                    let b = src_row[i];
                    let g = src_row[i + 1];
                    let r = src_row[i + 2];
                    let a = src_row[i + 3];
                    if a == 0 {
                        // Replace desktop pixel directly -> opaque color
                        dst_row[i..i + 4].copy_from_slice(&[b, g, r, 255]);
                    } else if (r | g | b) == 0 {
                        // XOR with 0 -> transparent
                        dst_row[i..i + 4].copy_from_slice(&[0, 0, 0, 0]);
                    } else {
                        // Visible XOR mask pixel -> render opaque so it stays crisp
                        dst_row[i..i + 4].copy_from_slice(&[b, g, r, 255]);
                    }
                }
            }
            Some((width, height, bgra))
        }
        _ => None,
    }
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

/// Accumulates fractional scroll deltas per axis (e.g. smooth touchpad events where
/// `|delta| < 1.0`) until crossing a full discrete notch (`±1.0`), avoiding over-scrolling
/// on X11/Wayland discrete-step APIs.
#[derive(Debug, Default, Clone, Copy)]
pub struct DiscreteWheelAccumulator {
    rem_x: f32,
    rem_y: f32,
}

impl DiscreteWheelAccumulator {
    /// Push `(dx, dy)` protocol notches and return `(steps_x, steps_y)` clamped to `[-10, 10]`.
    /// Sign reversals discard the opposite-direction remainder immediately.
    pub fn push(&mut self, dx: f32, dy: f32) -> (i32, i32) {
        let take = |rem: &mut f32, delta: f32| -> i32 {
            if !delta.is_finite() || delta.abs() <= f32::EPSILON {
                return 0;
            }
            if *rem != 0.0 && rem.signum() != delta.signum() {
                *rem = 0.0;
            }
            let total = *rem + delta;
            let steps = total.trunc() as i32;
            *rem = (total - steps as f32).clamp(-0.999, 0.999);
            steps.clamp(-10, 10)
        };
        (take(&mut self.rem_x, dx), take(&mut self.rem_y, dy))
    }
}

/// Callback invoked when Wayland Portal returns a fresh `restore_token` to persist.
pub type RestoreTokenCallback = Arc<dyn Fn(String) + Send + Sync>;

/// Native platform backend factory selecting:
/// - Windows 10+: DXGI Desktop Duplication + Win32 `SendInput`
/// - Linux: Wayland `xdg-desktop-portal` (`RemoteDesktop` + `ScreenCast`) + PipeWire, or X11/XTest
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
            let (capturer, injector) = windows::open_windows_host_session()?;
            Ok((Box::new(capturer), Box::new(injector)))
        }
        #[cfg(target_os = "linux")]
        {
            let is_wayland = std::env::var_os("WAYLAND_DISPLAY")
                .is_some_and(|v| !v.is_empty())
                || std::env::var("XDG_SESSION_TYPE")
                    .ok()
                    .is_some_and(|s| s.eq_ignore_ascii_case("wayland"));
            let has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());

            // Prefer Wayland Portal + PipeWire on Wayland sessions when compiled with PipeWire;
            // fall back automatically to pure-Rust X11/XTest on Xorg, Xvfb headless servers,
            // or Wayland environments without a RemoteDesktop portal.
            if cfg!(feature = "wayland-pipewire") && is_wayland {
                let saved = self
                    .wayland_restore_token
                    .lock()
                    .ok()
                    .and_then(|g| g.clone());
                match wayland::open_wayland_host_session(self.rt.clone(), saved) {
                    Ok((capturer, injector, new_token)) => {
                        if let Some(tok) = new_token {
                            if let Ok(mut g) = self.wayland_restore_token.lock() {
                                *g = Some(tok.clone());
                            }
                            if let Some(cb) = &self.on_restore_token {
                                cb(tok);
                            }
                        }
                        return Ok((Box::new(capturer), Box::new(injector)));
                    }
                    Err(wl_err) if has_x11 => {
                        tracing::warn!(
                            error = %wl_err,
                            "Wayland RemoteDesktop portal unavailable; falling back to X11 capture"
                        );
                        let (capturer, injector) = x11::open_x11_host_session()?;
                        return Ok((Box::new(capturer), Box::new(injector)));
                    }
                    Err(wl_err) => return Err(wl_err),
                }
            }

            if has_x11 {
                let (capturer, injector) = x11::open_x11_host_session()?;
                return Ok((Box::new(capturer), Box::new(injector)));
            }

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
            anyhow::bail!(
                "host capture/input is only supported on Windows and Linux (X11/Wayland); macOS is currently unsupported"
            )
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

    #[test]
    fn multi_monitor_virtual_desktop_mapping_handles_negative_and_secondary_screens() {
        let left_mon = MonitorRect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let primary_mon = MonitorRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let virtual_desk = MonitorRect {
            left: -1920,
            top: 0,
            right: 1920,
            bottom: 1080,
        };

        // Top-left of left monitor maps to (0, 0)
        assert_eq!(
            monitor_norm_to_virtual_abs(0.0, 0.0, left_mon, virtual_desk),
            (0, 0)
        );
        // Center of left monitor maps to ~25% of virtual width, 50% of height
        let (lx, ly) = monitor_norm_to_virtual_abs(0.5, 0.5, left_mon, virtual_desk);
        assert!((lx - 16384).abs() <= 20, "lx={lx}");
        assert!((ly - 32768).abs() <= 20, "ly={ly}");

        // Center of primary monitor maps to ~75% of virtual width
        let (px, py) = monitor_norm_to_virtual_abs(0.5, 0.5, primary_mon, virtual_desk);
        assert!((px - 49151).abs() <= 20, "px={px}");
        assert!((py - 32768).abs() <= 20, "py={py}");

        // Bottom-right of primary maps to (65535, 65535)
        assert_eq!(
            monitor_norm_to_virtual_abs(1.0, 1.0, primary_mon, virtual_desk),
            (65535, 65535)
        );
    }

    #[test]
    fn dxgi_pointer_conversion_handles_monochrome_color_and_masked_color() {
        // Monochrome 8x2 actual (height=4 in DXGI: 2 AND rows + 2 XOR rows)
        // Row 0: bit0=(and=0,xor=0 -> black), bit1=(and=0,xor=1 -> white), bit2=(and=1,xor=0 -> trans), bit3=(and=1,xor=1 -> inverted)
        let raw_mono = [
            0b0011_1111u8, // AND row 0
            0b1111_1111u8, // AND row 1 (all transparent unless halo)
            0b0101_0000u8, // XOR row 0
            0b0000_0000u8, // XOR row 1
        ];
        let (w, h, bgra) =
            convert_dxgi_pointer_to_bgra(DXGI_POINTER_MONOCHROME, 8, 4, 1, &raw_mono).unwrap();
        assert_eq!((w, h), (8, 2));
        assert_eq!(&bgra[0..4], &[0, 0, 0, 255]); // black
        assert_eq!(&bgra[4..8], &[255, 255, 255, 255]); // white
        assert_eq!(&bgra[12..16], &[20, 20, 20, 255]); // inverted caret stroke
        // Neighbor bit2 (index 2) gets white halo because bit3 is XOR
        assert_eq!(&bgra[8..12], &[255, 255, 255, 220]);

        // Color 2x1
        let raw_color = [10u8, 20, 30, 255, 40, 50, 60, 128];
        let (cw, ch, cbgra) =
            convert_dxgi_pointer_to_bgra(DXGI_POINTER_COLOR, 2, 1, 8, &raw_color).unwrap();
        assert_eq!((cw, ch), (2, 1));
        assert_eq!(cbgra, raw_color);

        // Masked color 2x1: px0 alpha=0 -> opaque, px1 alpha=0xff & rgb=0 -> transparent
        let raw_masked = [10u8, 20, 30, 0, 0, 0, 0, 255];
        let (mw, mh, mbgra) =
            convert_dxgi_pointer_to_bgra(DXGI_POINTER_MASKED_COLOR, 2, 1, 8, &raw_masked).unwrap();
        assert_eq!((mw, mh), (2, 1));
        assert_eq!(&mbgra[0..4], &[10, 20, 30, 255]);
        assert_eq!(&mbgra[4..8], &[0, 0, 0, 0]);
    }

    #[test]
    fn discrete_wheel_accumulator_aggregates_smooth_deltas_and_resets_on_reversal() {
        let mut acc = DiscreteWheelAccumulator::default();
        // Smooth downward touchpad deltas accumulate cleanly until crossing -1.0.
        assert_eq!(acc.push(0.0, -0.3), (0, 0));
        assert_eq!(acc.push(0.0, -0.3), (0, 0));
        assert_eq!(acc.push(0.0, -0.45), (0, -1));
        // Residual (-0.05) carries into the next tick, then resets immediately on sign reversal.
        assert_eq!(acc.push(0.0, -0.2), (0, 0));
        assert_eq!(acc.push(0.25, 0.3), (0, 0));
        assert_eq!(acc.push(0.8, 0.75), (1, 1));
        // Whole notches pass through verbatim and clamp at ±10.
        assert_eq!(acc.push(0.0, -1.0), (0, -1));
        assert_eq!(acc.push(25.0, -25.0), (10, -10));
        // Non-finite inputs are ignored.
        assert_eq!(acc.push(f32::NAN, f32::INFINITY), (0, 0));
    }
}
