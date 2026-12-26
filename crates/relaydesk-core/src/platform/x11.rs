#![cfg(target_os = "linux")]

use crate::capture::{CursorShapeData, CursorUpdate, ScreenCapturer};
use crate::codec::BgraFrame;
use crate::input::InputInjector;
use crate::platform::MonitorRect;
use anyhow::{Context, Result};
use relaydesk_proto::{DisplayInfo, DisplayResolution, MouseButton, UnifiedKeyCode};
use std::collections::{BTreeSet, HashMap};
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
    let initial_rect = displays[0].rect;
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
        screen_num,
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
        wheel_accum: crate::platform::DiscreteWheelAccumulator::default(),
    };
    Ok((capturer, injector))
}

#[derive(Clone)]
struct X11DisplayEntry {
    info: DisplayInfo,
    rect: MonitorRect,
    crtc: Option<randr::Crtc>,
    outputs: Vec<randr::Output>,
    rotation: randr::Rotation,
}

fn enumerate_x11_displays(
    conn: &RustConnection,
    root: Window,
    root_w: u32,
    root_h: u32,
) -> Vec<X11DisplayEntry> {
    let mut raw_entries: Vec<(MonitorRect, Option<randr::Crtc>, Vec<randr::Output>, randr::Rotation)> =
        Vec::new();
    if let Ok(cookie) = randr::get_screen_resources_current(conn, root) {
        if let Ok(res) = cookie.reply() {
            for &crtc in &res.crtcs {
                if let Ok(ci_cookie) = randr::get_crtc_info(conn, crtc, res.config_timestamp) {
                    if let Ok(ci) = ci_cookie.reply() {
                        if ci.width > 0 && ci.height > 0 && !ci.outputs.is_empty() {
                            raw_entries.push((
                                MonitorRect {
                                    left: ci.x as i32,
                                    top: ci.y as i32,
                                    right: (ci.x as i32) + (ci.width as i32),
                                    bottom: (ci.y as i32) + (ci.height as i32),
                                },
                                Some(crtc),
                                ci.outputs,
                                ci.rotation,
                            ));
                        }
                    }
                }
            }
        }
    }

    if raw_entries.is_empty() {
        raw_entries.push((
            MonitorRect {
                left: 0,
                top: 0,
                right: root_w as i32,
                bottom: root_h as i32,
            },
            None,
            Vec::new(),
            randr::Rotation::ROTATE0,
        ));
    }

    // Place primary (0, 0) monitor first, then sort left-to-right, top-to-bottom.
    raw_entries.sort_by_key(|(r, _, _, _)| (!(r.left == 0 && r.top == 0), r.left, r.top));

    raw_entries
        .into_iter()
        .enumerate()
        .map(|(idx, (r, crtc, outputs, rotation))| {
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
            X11DisplayEntry {
                info,
                rect: r,
                crtc,
                outputs,
                rotation,
            }
        })
        .collect()
}

pub struct X11Capturer {
    conn: RustConnection,
    root: Window,
    screen_num: usize,
    displays: Vec<X11DisplayEntry>,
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
        self.displays[self.active_index].rect
    }

    fn refresh_displays(&mut self) {
        let (root_w, root_h) = self
            .conn
            .setup()
            .roots
            .get(self.screen_num)
            .map(|s| (s.width_in_pixels.max(1) as u32, s.height_in_pixels.max(1) as u32))
            .unwrap_or((1920, 1080));
        self.displays = enumerate_x11_displays(&self.conn, self.root, root_w, root_h);
        self.active_index = self.active_index.min(self.displays.len().saturating_sub(1));
        let rect = self.active_rect();
        if let Ok(mut g) = self.shared_monitor.lock() {
            *g = rect;
        }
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
        self.displays.iter().map(|d| d.info.clone()).collect()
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

    fn available_resolutions(&self) -> Vec<DisplayResolution> {
        let mut set: BTreeSet<(u32, u32)> = BTreeSet::new();
        let entry = &self.displays[self.active_index];
        if let Ok(res_cookie) = randr::get_screen_resources_current(&self.conn, self.root) {
            if let Ok(res) = res_cookie.reply() {
                let mode_map: HashMap<u32, (u32, u32)> = res
                    .modes
                    .iter()
                    .map(|m| (m.id, (m.width as u32, m.height as u32)))
                    .collect();
                if let Some(&first_out) = entry.outputs.first() {
                    if let Ok(oi_cookie) =
                        randr::get_output_info(&self.conn, first_out, res.config_timestamp)
                    {
                        if let Ok(oi) = oi_cookie.reply() {
                            for mid in oi.modes {
                                if let Some(&(mw, mh)) = mode_map.get(&mid) {
                                    if mw >= 640 && mh >= 480 {
                                        set.insert((mw, mh));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let (cw, ch) = self.dimensions();
        if cw > 0 && ch > 0 {
            set.insert((cw, ch));
        }
        let mut out: Vec<DisplayResolution> = set
            .into_iter()
            .map(|(width, height)| DisplayResolution { width, height })
            .collect();
        out.sort_by(|a, b| {
            let area_a = (a.width as u64) * (a.height as u64);
            let area_b = (b.width as u64) * (b.height as u64);
            area_b.cmp(&area_a).then_with(|| b.width.cmp(&a.width))
        });
        out
    }

    fn set_resolution(&mut self, width: u32, height: u32) -> Result<()> {
        let entry = self.displays[self.active_index].clone();
        let crtc = entry
            .crtc
            .context("XRandR CRTC unavailable on this X11 display")?;
        let first_out = *entry
            .outputs
            .first()
            .context("XRandR output unavailable on this X11 display")?;

        let res = randr::get_screen_resources_current(&self.conn, self.root)?
            .reply()
            .context("XRandR get_screen_resources_current failed")?;
        let oi = randr::get_output_info(&self.conn, first_out, res.config_timestamp)?
            .reply()
            .context("XRandR get_output_info failed")?;

        let mut best_mode: Option<(u32, u32)> = None;
        for &mid in &oi.modes {
            if let Some(mi) = res.modes.iter().find(|m| m.id == mid) {
                if mi.width as u32 == width && mi.height as u32 == height {
                    if best_mode.is_none_or(|(_, clk)| mi.dot_clock > clk) {
                        best_mode = Some((mi.id, mi.dot_clock));
                    }
                }
            }
        }
        let (mode_id, _) = best_mode.with_context(|| {
            format!("XRandR output does not advertise {width}x{height} mode")
        })?;

        let mut max_w = (entry.rect.left.max(0) as u32) + width;
        let mut max_h = (entry.rect.top.max(0) as u32) + height;
        for (idx, d) in self.displays.iter().enumerate() {
            if idx != self.active_index {
                max_w = max_w.max(d.rect.right.max(1) as u32);
                max_h = max_h.max(d.rect.bottom.max(1) as u32);
            }
        }
        let screen_w = max_w.clamp(640, u16::MAX as u32) as u16;
        let screen_h = max_h.clamp(480, u16::MAX as u32) as u16;
        let mm_w = ((screen_w as u32) * 254 / 960).max(1);
        let mm_h = ((screen_h as u32) * 254 / 960).max(1);

        // Temporarily disable CRTC if shrinking screen bounds, update screen size, then apply mode.
        let cur_geom = xproto::get_geometry(&self.conn, self.root)?.reply()?;
        let growing = screen_w > cur_geom.width || screen_h > cur_geom.height;
        if growing {
            randr::set_screen_size(&self.conn, self.root, screen_w, screen_h, mm_w, mm_h)?;
        }
        let cfg = randr::set_crtc_config(
            &self.conn,
            crtc,
            CURRENT_TIME,
            res.config_timestamp,
            entry.rect.left as i16,
            entry.rect.top as i16,
            mode_id,
            entry.rotation,
            &entry.outputs,
        )?
        .reply()
        .context("XRandR set_crtc_config failed")?;
        if cfg.status != randr::SetConfig::SUCCESS {
            anyhow::bail!("XRandR set_crtc_config returned {:?}", cfg.status);
        }
        if !growing && (screen_w != cur_geom.width || screen_h != cur_geom.height) {
            let _ = randr::set_screen_size(&self.conn, self.root, screen_w, screen_h, mm_w, mm_h);
        }
        let _ = self.conn.flush();

        self.captured_first = false;
        self.last_frame.clear();
        self.last_cursor_pos = None;
        self.refresh_displays();
        info!(width, height, "X11 XRandR display resolution changed");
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
    wheel_accum: crate::platform::DiscreteWheelAccumulator,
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
        let (sx, sy) = self.wheel_accum.push(dx, dy);
        if sy != 0 {
            // X11 button 4 = scroll up (+dy), button 5 = scroll down (-dy).
            let btn = if sy > 0 { 4 } else { 5 };
            for _ in 0..sy.unsigned_abs() {
                self.send_button_click(btn);
            }
        }
        if sx != 0 {
            // X11 button 6 = scroll left (-dx), button 7 = scroll right (+dx).
            let btn = if sx > 0 { 7 } else { 6 };
            for _ in 0..sx.unsigned_abs() {
                self.send_button_click(btn);
            }
        }
        if sx != 0 || sy != 0 {
            self.conn.flush()?;
        }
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
