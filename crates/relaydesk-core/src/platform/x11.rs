#![cfg(target_os = "linux")]

use crate::capture::{CursorShapeData, CursorUpdate, ScreenCapturer};
use crate::codec::BgraFrame;
use crate::input::InputInjector;
use crate::platform::MonitorRect;
use anyhow::{Context, Result};
use relaydesk_proto::{DisplayInfo, MouseButton, UnifiedKeyCode};
use std::sync::{Arc, Mutex};
use tracing::{debug, info, warn};
use x11rb::CURRENT_TIME;
use x11rb::connection::Connection;
use x11rb::protocol::randr;
use x11rb::protocol::xfixes;
use x11rb::protocol::xproto::{
    self, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ImageFormat, KEY_PRESS_EVENT,
    KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT, Window,
};
use x11rb::protocol::xtest;
use x11rb::rust_connection::RustConnection;

/// Standard Linux Xorg / Xvfb offset between kernel evdev keycodes and X11 keycodes.
pub const X11_EVDEV_KEYCODE_OFFSET: i32 = 8;

/// Map `MouseButton` to X11 button number for `XTestFakeButtonEvent`.
pub const fn mouse_button_to_x11(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Middle => 2,
        MouseButton::Right => 3,
        MouseButton::Back => 8,
        MouseButton::Forward => 9,
    }
}

/// Map normalized `[0.0, 1.0]` coordinates inside `mon` to X11 root-window pixel coordinates.
pub fn monitor_norm_to_x11_root(x_norm: f32, y_norm: f32, mon: MonitorRect) -> (i16, i16) {
    let x = mon.left as f64 + (x_norm.clamp(0.0, 1.0) as f64) * ((mon.width() - 1).max(0) as f64);
    let y = mon.top as f64 + (y_norm.clamp(0.0, 1.0) as f64) * ((mon.height() - 1).max(0) as f64);
    (
        x.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16,
        y.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16,
    )
}

type ActiveMonitorShared = Arc<Mutex<MonitorRect>>;

/// Open a paired pure-Rust X11 screen capturer and XTest input injector.
/// Works on standard Linux Xorg desktops (Ubuntu X11, Xfce, Mint, i3) as well as headless
/// virtual X servers (`Xvfb`) without requiring Wayland portals or PipeWire C libraries.
pub fn open_x11_host_session() -> Result<(X11Capturer, X11Injector)> {
    let (cap_conn, screen_num) =
        RustConnection::connect(None).context("failed to connect to X11 display (check DISPLAY)")?;
    let screen = cap_conn
        .setup()
        .roots
        .get(screen_num)
        .context("X11 screen index out of range")?;
    let root = screen.root;
    let root_w = screen.width_in_pixels.max(1) as u32;
    let root_h = screen.height_in_pixels.max(1) as u32;

    let displays = enumerate_x11_displays(&cap_conn, root, root_w, root_h);
    let initial_rect = displays[0].1;
    let shared_monitor: ActiveMonitorShared = Arc::new(Mutex::new(initial_rect));

    let xfixes_available = xfixes::query_version(&cap_conn, 4, 0)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some();

    let (inj_conn, inj_screen_num) = RustConnection::connect(None)
        .context("failed to open X11 input connection")?;
    let inj_root = inj_conn
        .setup()
        .roots
        .get(inj_screen_num)
        .map(|s| s.root)
        .unwrap_or(root);
    // Verify XTest extension is available (fail softly if absent so viewing still works).
    if xtest::get_version(&inj_conn, 2, 1)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_none()
    {
        warn!("X11 XTest extension unavailable; remote input injection may not work");
    }

    info!(
        total_displays = displays.len(),
        width = initial_rect.width(),
        height = initial_rect.height(),
        xfixes = xfixes_available,
        "X11 host capture + XTest session initialized"
    );

    let capturer = X11Capturer {
        conn: cap_conn,
        root,
        displays,
        active_index: 0,
        shared_monitor: Arc::clone(&shared_monitor),
        xfixes_available,
        last_cursor_serial: 0,
        last_cursor_pos: None,
        cursor_updates: Vec::new(),
        last_frame: Vec::new(),
        captured_first: false,
        recycled_bgra: None,
    };
    let injector = X11Injector {
        conn: inj_conn,
        root: inj_root,
        active_monitor: shared_monitor,
    };
    Ok((capturer, injector))
}

fn enumerate_x11_displays(
    conn: &RustConnection,
    root: Window,
    root_w: u32,
    root_h: u32,
) -> Vec<(DisplayInfo, MonitorRect)> {
    let mut rects: Vec<MonitorRect> = Vec::new();
    if let Ok(cookie) = randr::get_screen_resources_current(conn, root) {
        if let Ok(res) = cookie.reply() {
            for &crtc in &res.crtcs {
                if let Ok(ci_cookie) = randr::get_crtc_info(conn, crtc, res.config_timestamp) {
                    if let Ok(ci) = ci_cookie.reply() {
                        if ci.width > 0 && ci.height > 0 && !ci.outputs.is_empty() {
                            rects.push(MonitorRect {
                                left: ci.x as i32,
                                top: ci.y as i32,
                                right: (ci.x as i32) + (ci.width as i32),
                                bottom: (ci.y as i32) + (ci.height as i32),
                            });
                        }
                    }
                }
            }
        }
    }

    if rects.is_empty() {
        rects.push(MonitorRect {
            left: 0,
            top: 0,
            right: root_w as i32,
            bottom: root_h as i32,
        });
    }

    // Place primary (0, 0) monitor first, then sort left-to-right, top-to-bottom.
    rects.sort_by_key(|r| (!(r.left == 0 && r.top == 0), r.left, r.top));

    rects
        .into_iter()
        .enumerate()
        .map(|(idx, r)| {
            let primary = idx == 0;
            let info = DisplayInfo {
                index: idx as u32,
                name: if primary {
                    format!("Display {} (Primary)", idx + 1)
                } else {
                    format!("Display {}", idx + 1)
                },
                width: r.width() as u32,
                height: r.height() as u32,
                x: r.left,
                y: r.top,
                primary,
            };
            (info, r)
        })
        .collect()
}

pub struct X11Capturer {
    conn: RustConnection,
    root: Window,
    displays: Vec<(DisplayInfo, MonitorRect)>,
    active_index: usize,
    shared_monitor: ActiveMonitorShared,
    xfixes_available: bool,
    last_cursor_serial: u32,
    last_cursor_pos: Option<(i16, i16)>,
    cursor_updates: Vec<CursorUpdate>,
    last_frame: Vec<u8>,
    captured_first: bool,
    recycled_bgra: Option<Vec<u8>>,
}

impl X11Capturer {
    fn active_rect(&self) -> MonitorRect {
        self.displays[self.active_index].1
    }

    fn poll_cursor(&mut self, rect: MonitorRect) {
        let w = rect.width().max(1) as f32;
        let h = rect.height().max(1) as f32;
        if self.xfixes_available {
            if let Ok(cookie) = xfixes::get_cursor_image(&self.conn) {
                if let Ok(cur) = cookie.reply() {
                    if cur.cursor_serial != self.last_cursor_serial
                        && cur.width > 0
                        && cur.height > 0
                        && cur.cursor_image.len() >= (cur.width as usize) * (cur.height as usize)
                    {
                        self.last_cursor_serial = cur.cursor_serial;
                        let count = (cur.width as usize) * (cur.height as usize);
                        let mut bgra = Vec::with_capacity(count * 4);
                        for &px in &cur.cursor_image[..count] {
                            // XFixes ARGB u32 in little-endian bytes is [B, G, R, A].
                            bgra.extend_from_slice(&px.to_le_bytes());
                        }
                        self.cursor_updates.push(CursorUpdate::Shape(CursorShapeData {
                            width: cur.width as u32,
                            height: cur.height as u32,
                            hotspot_x: cur.xhot as i32,
                            hotspot_y: cur.yhot as i32,
                            bgra,
                        }));
                    }
                    let pos = (cur.x, cur.y);
                    if self.last_cursor_pos != Some(pos) {
                        self.last_cursor_pos = Some(pos);
                        let rx = (cur.x as i32) - rect.left;
                        let ry = (cur.y as i32) - rect.top;
                        let inside =
                            rx >= 0 && ry >= 0 && rx < rect.width() && ry < rect.height();
                        self.cursor_updates.push(CursorUpdate::Position {
                            x_norm: (rx as f32 / w).clamp(0.0, 1.0),
                            y_norm: (ry as f32 / h).clamp(0.0, 1.0),
                            visible: inside,
                        });
                    }
                    return;
                }
            }
        }

        if let Ok(cookie) = xproto::query_pointer(&self.conn, self.root) {
            if let Ok(ptr) = cookie.reply() {
                let pos = (ptr.root_x, ptr.root_y);
                if self.last_cursor_pos != Some(pos) {
                    self.last_cursor_pos = Some(pos);
                    let rx = (ptr.root_x as i32) - rect.left;
                    let ry = (ptr.root_y as i32) - rect.top;
                    let inside = rx >= 0 && ry >= 0 && rx < rect.width() && ry < rect.height();
                    self.cursor_updates.push(CursorUpdate::Position {
                        x_norm: (rx as f32 / w).clamp(0.0, 1.0),
                        y_norm: (ry as f32 / h).clamp(0.0, 1.0),
                        visible: inside,
                    });
                }
            }
        }
    }
}

impl ScreenCapturer for X11Capturer {
    fn dimensions(&self) -> (u32, u32) {
        let r = self.active_rect();
        (r.width() as u32, r.height() as u32)
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        self.displays.iter().map(|(d, _)| d.clone()).collect()
    }

    fn active_display_index(&self) -> u32 {
        self.active_index as u32
    }

    fn select_display(&mut self, index: u32) -> Result<()> {
        let clamped = (index as usize).min(self.displays.len().saturating_sub(1));
        if clamped != self.active_index {
            self.active_index = clamped;
            self.captured_first = false;
            self.last_frame.clear();
            self.last_cursor_pos = None;
            let rect = self.active_rect();
            if let Ok(mut g) = self.shared_monitor.lock() {
                *g = rect;
            }
        }
        Ok(())
    }

    fn take_cursor_updates(&mut self) -> Vec<CursorUpdate> {
        std::mem::take(&mut self.cursor_updates)
    }

    fn reports_idle_frames(&self) -> bool {
        true
    }

    fn recycle_frame(&mut self, frame: BgraFrame) {
        self.recycled_bgra = Some(frame.data);
    }

    fn capture_frame(&mut self) -> Result<Option<BgraFrame>> {
        let rect = self.active_rect();
        let w = rect.width().max(1) as u32;
        let h = rect.height().max(1) as u32;

        self.poll_cursor(rect);

        let reply = xproto::get_image(
            &self.conn,
            ImageFormat::Z_PIXMAP,
            self.root,
            rect.left as i16,
            rect.top as i16,
            w as u16,
            h as u16,
            u32::MAX,
        )
        .context("X11 GetImage send failed")?
        .reply()
        .context("X11 GetImage reply failed")?;

        let row_bytes = (w as usize) * 4;
        let total_bytes = row_bytes * (h as usize);
        let mut bgra = self.recycled_bgra.take().unwrap_or_default();
        if bgra.len() != total_bytes {
            bgra.resize(total_bytes, 0);
        }

        if reply.data.len() >= total_bytes {
            bgra.copy_from_slice(&reply.data[..total_bytes]);
        } else if reply.data.len() >= (w as usize) * (h as usize) * 3 {
            // Packed 24-bit BGR fallback (rare Xvfb configurations).
            for (dst, src) in bgra
                .chunks_exact_mut(4)
                .zip(reply.data.chunks_exact(3))
            {
                dst[0] = src[0];
                dst[1] = src[1];
                dst[2] = src[2];
                dst[3] = 255;
            }
        } else {
            anyhow::bail!(
                "unexpected X11 GetImage byte length {} for {}x{} (depth {})",
                reply.data.len(),
                w,
                h,
                reply.depth
            );
        }

        if self.captured_first
            && self.last_frame.len() == bgra.len()
            && self.last_frame.as_slice() == bgra.as_slice()
        {
            self.recycled_bgra = Some(bgra);
            return Ok(None);
        }

        self.last_frame.clear();
        self.last_frame.extend_from_slice(&bgra);
        self.captured_first = true;

        Ok(Some(BgraFrame {
            width: w,
            height: h,
            stride: row_bytes,
            data: bgra,
        }))
    }
}

pub struct X11Injector {
    conn: RustConnection,
    root: Window,
    active_monitor: ActiveMonitorShared,
}

impl X11Injector {
    fn send_button_click(&self, x11_btn: u8) {
        let _ = xtest::fake_input(
            &self.conn,
            BUTTON_PRESS_EVENT,
            x11_btn,
            CURRENT_TIME,
            self.root,
            0,
            0,
            0,
        );
        let _ = xtest::fake_input(
            &self.conn,
            BUTTON_RELEASE_EVENT,
            x11_btn,
            CURRENT_TIME,
            self.root,
            0,
            0,
            0,
        );
    }
}

impl InputInjector for X11Injector {
    fn mouse_move(&mut self, x_norm: f32, y_norm: f32) -> Result<()> {
        let mon = self
            .active_monitor
            .lock()
            .map(|g| *g)
            .unwrap_or(MonitorRect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            });
        let (rx, ry) = monitor_norm_to_x11_root(x_norm, y_norm, mon);
        xtest::fake_input(
            &self.conn,
            MOTION_NOTIFY_EVENT,
            0,
            CURRENT_TIME,
            self.root,
            rx,
            ry,
            0,
        )?;
        self.conn.flush()?;
        Ok(())
    }

    fn mouse_button(&mut self, button: MouseButton, down: bool) -> Result<()> {
        let detail = mouse_button_to_x11(button);
        let ev = if down {
            BUTTON_PRESS_EVENT
        } else {
            BUTTON_RELEASE_EVENT
        };
        xtest::fake_input(&self.conn, ev, detail, CURRENT_TIME, self.root, 0, 0, 0)?;
        self.conn.flush()?;
        Ok(())
    }

    fn mouse_wheel(&mut self, dx: f32, dy: f32) -> Result<()> {
        if dy.abs() > f32::EPSILON {
            let steps = (dy.abs().round() as usize).clamp(1, 10);
            // X11 button 4 = scroll up (+dy), button 5 = scroll down (-dy).
            let btn = if dy > 0.0 { 4 } else { 5 };
            for _ in 0..steps {
                self.send_button_click(btn);
            }
        }
        if dx.abs() > f32::EPSILON {
            let steps = (dx.abs().round() as usize).clamp(1, 10);
            // X11 button 6 = scroll left (-dx), button 7 = scroll right (+dx).
            let btn = if dx > 0.0 { 7 } else { 6 };
            for _ in 0..steps {
                self.send_button_click(btn);
            }
        }
        self.conn.flush()?;
        Ok(())
    }

    fn key_event(&mut self, code: UnifiedKeyCode, down: bool) -> Result<()> {
        let keycode = (code.to_linux_evdev() + X11_EVDEV_KEYCODE_OFFSET) as u8;
        let ev = if down {
            KEY_PRESS_EVENT
        } else {
            KEY_RELEASE_EVENT
        };
        xtest::fake_input(&self.conn, ev, keycode, CURRENT_TIME, self.root, 0, 0, 0)?;
        self.conn.flush()?;
        Ok(())
    }

    fn text_input(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        if let Ok(mut cb) = arboard::Clipboard::new() {
            if cb.set_text(text.to_owned()).is_ok() {
                std::thread::sleep(std::time::Duration::from_millis(12));
                if let Err(e) = self.key_event(UnifiedKeyCode::ControlLeft, true) {
                    debug!(error = %e, "X11 text paste Ctrl down failed");
                }
                let _ = self.key_event(UnifiedKeyCode::KeyV, true);
                let _ = self.key_event(UnifiedKeyCode::KeyV, false);
                let _ = self.key_event(UnifiedKeyCode::ControlLeft, false);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x11_button_and_monitor_coordinate_mappings() {
        assert_eq!(mouse_button_to_x11(MouseButton::Left), 1);
        assert_eq!(mouse_button_to_x11(MouseButton::Middle), 2);
        assert_eq!(mouse_button_to_x11(MouseButton::Right), 3);
        assert_eq!(mouse_button_to_x11(MouseButton::Back), 8);
        assert_eq!(mouse_button_to_x11(MouseButton::Forward), 9);

        let right_mon = MonitorRect {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1080,
        };
        assert_eq!(monitor_norm_to_x11_root(0.0, 0.0, right_mon), (1920, 0));
        assert_eq!(monitor_norm_to_x11_root(1.0, 1.0, right_mon), (3839, 1079));
        let (mx, my) = monitor_norm_to_x11_root(0.5, 0.5, right_mon);
        assert!((mx - 2880).abs() <= 1);
        assert!((my - 540).abs() <= 1);
    }
}
