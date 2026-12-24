mod openh264_codec;

pub use openh264_codec::{OpenH264Decoder, OpenH264Encoder};

use bytes::Bytes;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CodecError {
    #[error("invalid frame dimensions: {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },

    #[error("BGRA buffer too small: expected at least {expected} bytes, got {actual}")]
    BufferTooSmall { expected: usize, actual: usize },

    #[error("YUV conversion failed: {0}")]
    YuvConversion(String),

    #[error("H.264 codec error: {0}")]
    H264(String),
}

/// Raw BGRA pixel frame (4 bytes per pixel, little-endian B, G, R, A).
#[derive(Debug, Clone)]
pub struct BgraFrame {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub data: Vec<u8>,
}

impl BgraFrame {
    pub fn from_tight(width: u32, height: u32, data: Vec<u8>) -> Result<Self, CodecError> {
        let stride = (width as usize) * 4;
        let expected = stride * (height as usize);
        if data.len() < expected {
            return Err(CodecError::BufferTooSmall {
                expected,
                actual: data.len(),
            });
        }
        Ok(Self {
            width,
            height,
            stride,
            data,
        })
    }
}

/// Encoded H.264 Annex-B output packet.
#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub width: u32,
    pub height: u32,
    pub keyframe: bool,
    pub data: Bytes,
}

impl EncodedPacket {
    pub fn into_video_frame(self, timestamp_ms: u64) -> relaydesk_proto::VideoFrame {
        relaydesk_proto::VideoFrame {
            width: self.width,
            height: self.height,
            keyframe: self.keyframe,
            timestamp_ms,
            data: self.data,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct EncoderConfig {
    pub bitrate_bps: u32,
    pub max_fps: f32,
    /// Skip encoding when consecutive captured frames are byte-identical (unless `force_idr`).
    pub skip_identical_frames: bool,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            bitrate_bps: 3_000_000,
            max_fps: 30.0,
            skip_identical_frames: true,
        }
    }
}

/// Abstraction over H.264 video encoders (MVP: OpenH264 software; Phase 2: MediaFoundation/VA-API).
pub trait VideoEncoder: Send {
    fn encode(
        &mut self,
        frame: &BgraFrame,
        force_idr: bool,
    ) -> Result<Option<EncodedPacket>, CodecError>;

    fn set_bitrate(&mut self, bitrate_bps: u32);
}

/// Abstraction over H.264 video decoders (MVP: OpenH264 software; Phase 2: hardware decode).
pub trait VideoDecoder: Send {
    fn decode(&mut self, nal_annex_b: &[u8]) -> Result<Option<BgraFrame>, CodecError>;
}

/// Fast full-frame change check (inspired by rustdesk `would_block_if_equal`).
/// Returns `true` if `curr` differs from `prev` (and updates `prev`).
pub(crate) fn update_if_changed(prev: &mut Vec<u8>, curr: &[u8]) -> bool {
    if prev.len() == curr.len() && prev.as_slice() == curr {
        return false;
    }
    prev.clear();
    prev.extend_from_slice(curr);
    true
}
