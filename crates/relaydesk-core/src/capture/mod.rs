use crate::codec::BgraFrame;
use anyhow::Result;
use relaydesk_proto::{DisplayInfo, DisplayResolution};

/// Decoded hardware cursor image in tightly-packed BGRA format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorShapeData {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub bgra: Vec<u8>,
}

/// Incremental remote hardware cursor update emitted by a `ScreenCapturer`.
#[derive(Debug, Clone, PartialEq)]
pub enum CursorUpdate {
    Shape(CursorShapeData),
    Position {
        x_norm: f32,
        y_norm: f32,
        visible: bool,
    },
}

/// Platform-agnostic screen capture interface.
/// Returns `Ok(None)` when no new frame is ready yet (e.g. desktop idle / timeout).
pub trait ScreenCapturer: Send {
    fn dimensions(&self) -> (u32, u32);
    fn capture_frame(&mut self) -> Result<Option<BgraFrame>>;

    /// List available displays on this host. Defaults to a single primary display.
    fn displays(&self) -> Vec<DisplayInfo> {
        let (w, h) = self.dimensions();
        vec![DisplayInfo {
            index: 0,
            name: "Display 1".to_string(),
            width: w,
            height: h,
            x: 0,
            y: 0,
            primary: true,
        }]
    }

    /// Currently selected display index.
    fn active_display_index(&self) -> u32 {
        0
    }

    /// Switch active capture display (no-op on single-monitor capturers).
    fn select_display(&mut self, _index: u32) -> Result<()> {
        Ok(())
    }

    /// Returns `true` when the capturer is operating on a headless / monitor-less desktop
    /// (e.g. Windows GDI fallback because no physical monitor output is attached).
    fn is_headless(&self) -> bool {
        false
    }

    /// List unique resolutions supported by the currently active display (sorted largest first).
    fn available_resolutions(&self) -> Vec<DisplayResolution> {
        let (w, h) = self.dimensions();
        if w > 0 && h > 0 {
            vec![DisplayResolution {
                width: w,
                height: h,
            }]
        } else {
            Vec::new()
        }
    }

    /// Change the currently active display's resolution.
    fn set_resolution(&mut self, _width: u32, _height: u32) -> Result<()> {
        anyhow::bail!("changing display resolution is not supported on this host backend")
    }

    /// Drain any pending hardware cursor shape/position updates produced since the last call.
    fn take_cursor_updates(&mut self) -> Vec<CursorUpdate> {
        Vec::new()
    }

    /// Returns `true` if this capturer already filters unchanged desktop frames at the OS level
    /// (e.g. Windows DXGI `LastPresentTime`), allowing encoders to skip redundant full-frame memcmp.
    fn reports_idle_frames(&self) -> bool {
        false
    }

    /// Return a previously captured `BgraFrame` so the capturer can reuse its heap allocation
    /// on the next frame instead of allocating/zeroing 8–33 MB per frame.
    fn recycle_frame(&mut self, _frame: BgraFrame) {}
}
