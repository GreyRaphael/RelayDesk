use crate::codec::BgraFrame;
use anyhow::Result;

/// Platform-agnostic screen capture interface.
/// Returns `Ok(None)` when no new frame is ready yet (e.g. desktop idle / timeout).
pub trait ScreenCapturer: Send {
    fn dimensions(&self) -> (u32, u32);
    fn capture_frame(&mut self) -> Result<Option<BgraFrame>>;
}
