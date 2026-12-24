use crate::codec::BgraFrame;
use anyhow::Result;
use relaydesk_proto::DisplayInfo;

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

    /// Drain any pending hardware cursor shape/position updates produced since the last call.
    fn take_cursor_updates(&mut self) -> Vec<CursorUpdate> {
        Vec::new()
    }
}
