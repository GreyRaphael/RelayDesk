#[cfg(any(target_os = "android", test))]
mod mediacodec_codec;
#[cfg(target_os = "windows")]
mod mf_codec;
mod openh264_codec;
#[cfg(target_os = "linux")]
mod vaapi_codec;

#[cfg(target_os = "android")]
pub use mediacodec_codec::MediaCodecH264Decoder;
#[cfg(target_os = "windows")]
pub use mf_codec::{MfH264Decoder, MfH264Encoder};
pub use openh264_codec::{OpenH264Decoder, OpenH264Encoder};
#[cfg(target_os = "linux")]
pub use vaapi_codec::{VaapiH264Decoder, VaapiH264Encoder};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use yuvutils_rs::{
    BufferStoreMut, YuvBiPlanarImage, YuvBiPlanarImageMut, YuvConversionMode, YuvRange,
    YuvStandardMatrix, bgra_to_yuv_nv12, yuv_nv12_to_bgra,
};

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

    #[error("hardware codec unavailable: {0}")]
    HardwareUnavailable(String),
}

/// User preference for H.264 hardware vs software encoding/decoding.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodecPreference {
    /// Prefer platform hardware codec (MediaFoundation on Windows, VA-API on Linux)
    /// and transparently fall back to OpenH264 software when unavailable.
    #[default]
    Auto,
    /// Require hardware codec; fail if unavailable.
    HardwareOnly,
    /// Always use OpenH264 software codec.
    SoftwareOnly,
}

impl CodecPreference {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto (HW -> SW)",
            Self::HardwareOnly => "Hardware Only",
            Self::SoftwareOnly => "Software (OpenH264)",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Auto => Self::SoftwareOnly,
            Self::SoftwareOnly => Self::HardwareOnly,
            Self::HardwareOnly => Self::Auto,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecBackend {
    OpenH264,
    Vaapi,
    MediaFoundation,
    MediaCodec,
}

impl CodecBackend {
    pub const fn label(self) -> &'static str {
        match self {
            Self::OpenH264 => "SW: OpenH264",
            Self::Vaapi => "HW: VA-API",
            Self::MediaFoundation => "HW: MediaFoundation",
            Self::MediaCodec => "HW: MediaCodec",
        }
    }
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

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EncoderConfig {
    pub bitrate_bps: u32,
    pub max_fps: f32,
    /// Skip encoding when consecutive captured frames are byte-identical (unless `force_idr`).
    pub skip_identical_frames: bool,
    pub preference: CodecPreference,
}

impl Default for EncoderConfig {
    fn default() -> Self {
        Self {
            bitrate_bps: 3_000_000,
            max_fps: 30.0,
            skip_identical_frames: true,
            preference: CodecPreference::Auto,
        }
    }
}

/// Abstraction over H.264 video encoders (OpenH264 software, MediaFoundation HW, VA-API HW).
/// Always constructed and used on the dedicated encode thread (no `Send` bound needed for
/// platform GPU/COM handles).
pub trait VideoEncoder {
    fn encode(
        &mut self,
        frame: &BgraFrame,
        force_idr: bool,
    ) -> Result<Option<EncodedPacket>, CodecError>;

    /// Re-encode the most recently encoded frame (e.g. for async pipeline draining or static
    /// clarity refinement) reusing cached YUV/NV12 conversion buffers when available.
    fn encode_repeat(&mut self, frame: &BgraFrame) -> Result<Option<EncodedPacket>, CodecError> {
        self.encode(frame, false)
    }

    fn set_bitrate(&mut self, bitrate_bps: u32);

    /// Pre-initialize internal encoder state for `(width, height)` before the first frame
    /// arrives so hardware/software setup is hidden behind session network handshakes.
    fn prewarm(&mut self, _width: u32, _height: u32) -> Result<(), CodecError> {
        Ok(())
    }

    /// Update whether the encoder skips byte-identical frames (disabled when the OS capturer
    /// already filters idle frames via DXGI `LastPresentTime`).
    fn set_skip_identical_frames(&mut self, _skip: bool) {}

    /// Returns `true` when the active encoder runs an asynchronous pipeline that may buffer
    /// 1+ frames internally (e.g. Windows async Media Foundation H.264 MFT), requiring
    /// repeat-frame draining once screen capture settles.
    fn is_async_pipeline(&self) -> bool {
        false
    }
}

/// Computes strictly monotonic Media Foundation 100-nanosecond (HNS) timestamps driven by
/// real wall-clock intervals instead of fixed synthetic `1/fps` steps.
///
/// Feeding fixed `1/30s` timestamps into a variable-fps idle-skipping desktop stream makes
/// hardware rate control starve low-fps updates (e.g. 8 fps only gets `8/30` of target bitrate).
/// Clamping intervals to `[4 ms, 250 ms]` lets sparse updates spend a full bitrate budget per
/// frame without overflowing the encoder's VBV after multi-second idle pauses.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
#[derive(Debug, Clone)]
pub(crate) struct WallClockPtsTracker {
    nominal_duration_hns: i64,
    next_pts_hns: i64,
    last_frame_at: Option<std::time::Instant>,
}

#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
impl WallClockPtsTracker {
    pub(crate) const MIN_DELTA_HNS: i64 = 40_000; // 4 ms
    pub(crate) const MAX_DELTA_HNS: i64 = 2_500_000; // 250 ms (4 fps floor)

    pub(crate) fn new(max_fps: f32) -> Self {
        let fps = (max_fps.round() as i64).clamp(1, 240);
        let nominal_duration_hns = (10_000_000 / fps).clamp(Self::MIN_DELTA_HNS, Self::MAX_DELTA_HNS);
        Self {
            nominal_duration_hns,
            next_pts_hns: 0,
            last_frame_at: None,
        }
    }

    pub(crate) fn next_sample_timing(&mut self, now: std::time::Instant) -> (i64, i64) {
        let duration_hns = match self.last_frame_at {
            None => self.nominal_duration_hns,
            Some(prev) => {
                let elapsed_hns = now
                    .saturating_duration_since(prev)
                    .as_nanos()
                    .saturating_div(100)
                    .min(Self::MAX_DELTA_HNS as u128) as i64;
                elapsed_hns.clamp(Self::MIN_DELTA_HNS, Self::MAX_DELTA_HNS)
            }
        };
        let pts_hns = self.next_pts_hns;
        self.next_pts_hns = self.next_pts_hns.saturating_add(duration_hns);
        self.last_frame_at = Some(now);
        (pts_hns, duration_hns)
    }
}

/// Abstraction over H.264 video decoders (OpenH264 software, MediaFoundation DXVA, VA-API HW).
/// Always constructed and used on the dedicated decode thread.
pub trait VideoDecoder {
    fn decode(&mut self, nal_annex_b: &[u8]) -> Result<Option<BgraFrame>, CodecError>;

    /// Non-blocking poll for asynchronously buffered output frames (e.g. Android `MediaCodec`)
    /// when a static remote desktop stops sending new input packets.
    fn poll_output(&mut self) -> Result<Option<BgraFrame>, CodecError> {
        Ok(None)
    }
}

/// Create the best available H.264 encoder according to `cfg.preference`.
pub fn create_encoder(
    cfg: EncoderConfig,
) -> Result<(Box<dyn VideoEncoder>, CodecBackend), CodecError> {
    match cfg.preference {
        CodecPreference::SoftwareOnly => Ok((
            Box::new(OpenH264Encoder::new(cfg)),
            CodecBackend::OpenH264,
        )),
        CodecPreference::Auto => {
            if let Ok(hw) = try_create_hw_encoder(cfg) {
                return Ok(hw);
            }
            Ok((Box::new(OpenH264Encoder::new(cfg)), CodecBackend::OpenH264))
        }
        CodecPreference::HardwareOnly => try_create_hw_encoder(cfg),
    }
}

/// Create the best available H.264 decoder according to `pref`.
pub fn create_decoder(
    pref: CodecPreference,
) -> Result<(Box<dyn VideoDecoder>, CodecBackend), CodecError> {
    match pref {
        CodecPreference::SoftwareOnly => Ok((
            Box::new(OpenH264Decoder::new()?),
            CodecBackend::OpenH264,
        )),
        CodecPreference::Auto => {
            if let Ok(hw) = try_create_hw_decoder() {
                return Ok(hw);
            }
            Ok((Box::new(OpenH264Decoder::new()?), CodecBackend::OpenH264))
        }
        CodecPreference::HardwareOnly => try_create_hw_decoder(),
    }
}

fn try_create_hw_encoder(
    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(unused_variables))]
    cfg: EncoderConfig,
) -> Result<(Box<dyn VideoEncoder>, CodecBackend), CodecError> {
    #[cfg(target_os = "linux")]
    {
        let enc = VaapiH264Encoder::new(cfg)?;
        Ok((Box::new(enc), CodecBackend::Vaapi))
    }
    #[cfg(target_os = "windows")]
    {
        let enc = MfH264Encoder::new(cfg)?;
        Ok((Box::new(enc), CodecBackend::MediaFoundation))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    Err(CodecError::HardwareUnavailable(
        "no hardware H.264 encoder registered for this platform".into(),
    ))
}

fn try_create_hw_decoder() -> Result<(Box<dyn VideoDecoder>, CodecBackend), CodecError> {
    #[cfg(target_os = "android")]
    {
        let dec = MediaCodecH264Decoder::new()?;
        Ok((Box::new(dec), CodecBackend::MediaCodec))
    }
    #[cfg(target_os = "linux")]
    {
        let dec = VaapiH264Decoder::new()?;
        Ok((Box::new(dec), CodecBackend::Vaapi))
    }
    #[cfg(target_os = "windows")]
    {
        let dec = MfH264Decoder::new()?;
        Ok((Box::new(dec), CodecBackend::MediaFoundation))
    }
    #[cfg(not(any(target_os = "android", target_os = "linux", target_os = "windows")))]
    Err(CodecError::HardwareUnavailable(
        "no hardware H.264 decoder registered for this platform".into(),
    ))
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

/// Convert BGRA frame (even width/height) directly into a single contiguous NV12 buffer
/// (`Y` plane followed immediately by interleaved `UV` plane) using SIMD `yuvutils-rs`.
/// Avoids intermediate `y_plane` + `uv_plane` allocations and copies.
pub fn bgra_to_nv12_packed(
    bgra: &[u8],
    bgra_stride: usize,
    width: u32,
    height: u32,
    nv12_out: &mut Vec<u8>,
) -> Result<(), CodecError> {
    let w = width & !1;
    let h = height & !1;
    if w == 0 || h == 0 {
        return Err(CodecError::InvalidDimensions { width, height });
    }
    let min_bytes = bgra_stride.saturating_mul(h as usize);
    if bgra.len() < min_bytes || bgra_stride < (w as usize) * 4 {
        return Err(CodecError::BufferTooSmall {
            expected: min_bytes,
            actual: bgra.len(),
        });
    }

    let y_len = (w as usize) * (h as usize);
    let uv_len = (w as usize) * ((h as usize) / 2);
    nv12_out.resize(y_len + uv_len, 0);
    let (y_slice, uv_slice) = nv12_out.split_at_mut(y_len);

    let mut bi_planar = YuvBiPlanarImageMut {
        y_plane: BufferStoreMut::Borrowed(y_slice),
        y_stride: w,
        uv_plane: BufferStoreMut::Borrowed(uv_slice),
        uv_stride: w,
        width: w,
        height: h,
    };

    bgra_to_yuv_nv12(
        &mut bi_planar,
        bgra,
        bgra_stride as u32,
        YuvRange::Limited,
        YuvStandardMatrix::Bt601,
        YuvConversionMode::Fast,
    )
    .map_err(|e| CodecError::YuvConversion(format!("{e:?}")))
}

/// Convert NV12 (`y` + interleaved `uv`) to tightly packed BGRA using SIMD `yuvutils-rs`.
pub fn nv12_to_bgra(
    y: &[u8],
    y_stride: u32,
    uv: &[u8],
    uv_stride: u32,
    width: u32,
    height: u32,
) -> Result<BgraFrame, CodecError> {
    let w = width & !1;
    let h = height & !1;
    if w == 0 || h == 0 {
        return Err(CodecError::InvalidDimensions { width, height });
    }

    let bi_planar = YuvBiPlanarImage {
        y_plane: y,
        y_stride,
        uv_plane: uv,
        uv_stride,
        width: w,
        height: h,
    };

    let bgra_stride = (w as usize) * 4;
    let mut bgra = vec![0u8; bgra_stride * (h as usize)];
    yuv_nv12_to_bgra(
        &bi_planar,
        &mut bgra,
        bgra_stride as u32,
        YuvRange::Limited,
        YuvStandardMatrix::Bt601,
        YuvConversionMode::Fast,
    )
    .map_err(|e| CodecError::YuvConversion(format!("{e:?}")))?;

    Ok(BgraFrame {
        width: w,
        height: h,
        stride: bgra_stride,
        data: bgra,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nv12_roundtrip_preserves_colors() {
        let (w, h) = (320u32, 180u32);
        let stride = (w as usize) * 4;
        let mut src = vec![0u8; stride * (h as usize)];
        let (chunks, _) = src.as_chunks_mut::<4>();
        for px in chunks {
            *px = [30, 200, 40, 255];
        }
        let mut packed = Vec::new();
        bgra_to_nv12_packed(&src, stride, w, h, &mut packed).unwrap();
        let y_len = (w as usize) * (h as usize);
        assert_eq!(packed.len(), y_len + y_len / 2);
        let dst = nv12_to_bgra(&packed[..y_len], w, &packed[y_len..], w, w, h).unwrap();
        assert_eq!((dst.width, dst.height), (w, h));
        // Green channel must stay dominant after BT.601 limited roundtrip.
        assert!(dst.data[1] > 170 && dst.data[0] < 70 && dst.data[2] < 70);
    }

    #[test]
    fn factory_auto_selects_working_codec_and_software_only_uses_openh264() {
        let (_, sw_enc) = create_encoder(EncoderConfig {
            preference: CodecPreference::SoftwareOnly,
            ..Default::default()
        })
        .unwrap();
        let (_, sw_dec) = create_decoder(CodecPreference::SoftwareOnly).unwrap();
        assert_eq!(sw_enc, CodecBackend::OpenH264);
        assert_eq!(sw_dec, CodecBackend::OpenH264);

        let (_, auto_enc) = create_encoder(EncoderConfig::default()).unwrap();
        let (_, auto_dec) = create_decoder(CodecPreference::Auto).unwrap();
        assert!(matches!(
            auto_enc,
            CodecBackend::OpenH264 | CodecBackend::Vaapi | CodecBackend::MediaFoundation
        ));
        assert!(matches!(
            auto_dec,
            CodecBackend::OpenH264
                | CodecBackend::Vaapi
                | CodecBackend::MediaFoundation
                | CodecBackend::MediaCodec
        ));
    }

    #[test]
    fn wall_clock_pts_tracker_scales_low_fps_and_clamps_idle_and_bursts() {
        use std::time::{Duration, Instant};

        let t0 = Instant::now();
        let mut pts = WallClockPtsTracker::new(30.0);

        // Frame 0 uses nominal 30fps duration (~33.3ms).
        let (p0, d0) = pts.next_sample_timing(t0);
        assert_eq!(p0, 0);
        assert_eq!(d0, 333_333);

        // 8 fps cadence (~125ms gap) advances PTS by ~125ms so rate control allocates ~3.75x
        // more per-frame budget instead of starving at 8/30 of target bitrate.
        let (p1, d1) = pts.next_sample_timing(t0 + Duration::from_millis(125));
        assert_eq!(p1, 333_333);
        assert_eq!(d1, 1_250_000);

        // Sub-4ms priming burst stays strictly monotonic with 4ms floor.
        let (p2, d2) = pts.next_sample_timing(t0 + Duration::from_millis(126));
        assert_eq!(p2, p1 + d1);
        assert_eq!(d2, WallClockPtsTracker::MIN_DELTA_HNS);

        // Long idle pause (10s) is clamped to 250ms ceiling to prevent VBV overshoot.
        let (p3, d3) = pts.next_sample_timing(t0 + Duration::from_secs(10));
        assert_eq!(p3, p2 + d2);
        assert_eq!(d3, WallClockPtsTracker::MAX_DELTA_HNS);
    }
}
