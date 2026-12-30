#[cfg(any(target_os = "android", test))]
mod mediacodec_codec;
#[cfg(target_os = "windows")]
pub(crate) mod mf_codec;
mod openh264_codec;
#[cfg(target_os = "linux")]
mod vaapi_codec;

#[cfg(target_os = "android")]
pub use mediacodec_codec::{MediaCodecH264Decoder, MediaCodecVideoDecoder};
#[cfg(target_os = "windows")]
pub use mf_codec::{MfH264Decoder, MfH264Encoder};
pub use openh264_codec::{OpenH264Decoder, OpenH264Encoder};
pub use relaydesk_proto::VideoCodec;
#[cfg(target_os = "linux")]
pub use vaapi_codec::{VaapiH264Decoder, VaapiH264Encoder, VaapiVideoDecoder, VaapiVideoEncoder};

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

/// Initial minimum QP floor used for the very first IDR frame on Windows Media Foundation so
/// complex 1080p desktops do not burst 400+ KB into fresh WSS TCP slow-start windows.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const STARTUP_IDR_MIN_QP: u32 = 34;

/// Steady-state minimum QP floor restored immediately after frame #0 so text converges razor-sharp.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const STEADY_MIN_QP: u32 = 22;

/// Global user preference for video compression standard (H.265 vs H.264).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodecPreference {
    /// Prefer H.265 (HEVC) when both host and viewer support hardware H.265, with automatic
    /// seamless fallback to H.264 otherwise.
    #[default]
    Auto,
    /// Force H.264 compatibility mode (disables H.265 negotiation).
    H264Only,
}

impl VideoCodecPreference {
    pub const fn next(self) -> Self {
        match self {
            Self::Auto => Self::H264Only,
            Self::H264Only => Self::Auto,
        }
    }
}

/// User preference for hardware vs software encoding/decoding.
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

/// Encoded H.264 / H.265 Annex-B output packet.
#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub keyframe: bool,
    pub data: Bytes,
}

impl EncodedPacket {
    pub fn into_video_frame(self, timestamp_ms: u64) -> relaydesk_proto::VideoFrame {
        relaydesk_proto::VideoFrame {
            codec: self.codec,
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

    /// Video compression standard produced by this encoder instance.
    fn codec(&self) -> VideoCodec {
        VideoCodec::H264
    }

    /// Optional runtime minimum QP floor (used by Windows Media Foundation encoders to keep the
    /// very first IDR frame lightweight before restoring sharp steady-state QP).
    fn set_min_qp(&mut self, _min_qp: Option<u32>) {}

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
/// Clamping intervals to `[4 ms, 66.7 ms]` lets mildly variable-fps updates spend a healthy
/// per-frame budget without letting 4-6 fps or post-idle frames multiply per-frame bit allocation
/// by 5-7x and blow past CBR/VBV ceilings on relay links.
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
    pub(crate) const MAX_DELTA_HNS: i64 = 666_667; // ~66.7 ms (15 fps floor; 2x 30fps frame)

    pub(crate) fn new(max_fps: f32) -> Self {
        let fps = (max_fps.round() as i64).clamp(1, 240);
        let nominal_duration_hns = (10_000_000 / fps).clamp(Self::MIN_DELTA_HNS, Self::MAX_DELTA_HNS);
        Self {
            nominal_duration_hns,
            next_pts_hns: 0,
            last_frame_at: None,
        }
    }

    pub(crate) fn retarget_fps(&mut self, max_fps: f32) {
        let fps = (max_fps.round() as i64).clamp(1, 240);
        self.nominal_duration_hns =
            (10_000_000 / fps).clamp(Self::MIN_DELTA_HNS, Self::MAX_DELTA_HNS);
        self.last_frame_at = None;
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

/// Abstraction over H.264 / H.265 video decoders (OpenH264 SW, MediaFoundation DXVA, VA-API,
/// Android MediaCodec). Always constructed and used on the dedicated decode thread.
pub trait VideoDecoder {
    fn decode(&mut self, nal_annex_b: &[u8]) -> Result<Option<BgraFrame>, CodecError>;

    /// Decode a packet while providing authoritative frame dimensions from the wire header
    /// (avoids complex HEVC SPS parsing when configuring Android `MediaCodec` for H.265).
    fn decode_with_dims(
        &mut self,
        nal_annex_b: &[u8],
        _width: u32,
        _height: u32,
    ) -> Result<Option<BgraFrame>, CodecError> {
        self.decode(nal_annex_b)
    }

    /// Non-blocking poll for asynchronously buffered output frames (e.g. Android `MediaCodec`)
    /// when a static remote desktop stops sending new input packets.
    fn poll_output(&mut self) -> Result<Option<BgraFrame>, CodecError> {
        Ok(None)
    }
}

/// Probe whether this platform has a working hardware H.265 (HEVC) decoder.
pub fn supports_hw_h265_decoder() -> bool {
    #[cfg(target_os = "android")]
    {
        mediacodec_codec::supports_hw_h265_decoder()
    }
    #[cfg(target_os = "linux")]
    {
        vaapi_codec::supports_hw_h265_decoder()
    }
    #[cfg(target_os = "windows")]
    {
        mf_codec::supports_hw_h265_decoder()
    }
    #[cfg(not(any(target_os = "android", target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

/// Probe whether this platform has a working hardware H.265 (HEVC) encoder.
pub fn supports_hw_h265_encoder() -> bool {
    #[cfg(target_os = "linux")]
    {
        vaapi_codec::supports_hw_h265_encoder()
    }
    #[cfg(target_os = "windows")]
    {
        mf_codec::supports_hw_h265_encoder()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

/// Ordered video codecs this viewer can decode given the user's global codec preferences.
pub fn supported_viewer_codecs(
    pref: CodecPreference,
    video_pref: VideoCodecPreference,
) -> Vec<VideoCodec> {
    if pref != CodecPreference::SoftwareOnly
        && video_pref == VideoCodecPreference::Auto
        && supports_hw_h265_decoder()
    {
        vec![VideoCodec::H265, VideoCodec::H264]
    } else {
        vec![VideoCodec::H264]
    }
}

/// Pure codec negotiation helper shared by host invite prewarm and `SessionHello` handshake.
pub fn negotiate_video_codec(
    viewer_codecs: &[VideoCodec],
    pref: CodecPreference,
    video_pref: VideoCodecPreference,
    host_has_hw_h265: bool,
) -> VideoCodec {
    if pref != CodecPreference::SoftwareOnly
        && video_pref == VideoCodecPreference::Auto
        && host_has_hw_h265
        && viewer_codecs.contains(&VideoCodec::H265)
    {
        VideoCodec::H265
    } else {
        VideoCodec::H264
    }
}

/// Preferred codec to pre-warm on an idle host (H.265 when allowed & hardware-backed, else H.264).
#[cfg(feature = "host")]
pub fn host_preferred_video_codec(
    pref: CodecPreference,
    video_pref: VideoCodecPreference,
) -> VideoCodec {
    if pref != CodecPreference::SoftwareOnly
        && video_pref == VideoCodecPreference::Auto
        && supports_hw_h265_encoder()
    {
        VideoCodec::H265
    } else {
        VideoCodec::H264
    }
}

/// Create the best available H.264 encoder according to `cfg.preference`.
pub fn create_encoder(
    cfg: EncoderConfig,
) -> Result<(Box<dyn VideoEncoder>, CodecBackend), CodecError> {
    create_encoder_for(VideoCodec::H264, cfg)
}

/// Create the best available encoder for `codec` according to `cfg.preference`.
/// Under `CodecPreference::Auto`, transparently cascades `HW H.265 -> HW H.264 -> SW OpenH264`.
pub fn create_encoder_for(
    codec: VideoCodec,
    cfg: EncoderConfig,
) -> Result<(Box<dyn VideoEncoder>, CodecBackend), CodecError> {
    match cfg.preference {
        CodecPreference::SoftwareOnly => Ok((
            Box::new(OpenH264Encoder::new(cfg)),
            CodecBackend::OpenH264,
        )),
        CodecPreference::Auto => {
            if let Ok(hw) = try_create_hw_encoder_for(codec, cfg) {
                return Ok(hw);
            }
            if codec == VideoCodec::H265
                && let Ok(hw_h264) = try_create_hw_encoder_for(VideoCodec::H264, cfg)
            {
                return Ok(hw_h264);
            }
            Ok((Box::new(OpenH264Encoder::new(cfg)), CodecBackend::OpenH264))
        }
        CodecPreference::HardwareOnly => try_create_hw_encoder_for(codec, cfg),
    }
}

/// Create the best available H.264 decoder according to `pref`.
pub fn create_decoder(
    pref: CodecPreference,
) -> Result<(Box<dyn VideoDecoder>, CodecBackend), CodecError> {
    create_decoder_for(VideoCodec::H264, pref)
}

/// Create the best available decoder for `codec` according to `pref`.
pub fn create_decoder_for(
    codec: VideoCodec,
    pref: CodecPreference,
) -> Result<(Box<dyn VideoDecoder>, CodecBackend), CodecError> {
    if codec == VideoCodec::H265 {
        if pref == CodecPreference::SoftwareOnly {
            return Err(CodecError::HardwareUnavailable(
                "software H.265 decoder is not available; use H.264".into(),
            ));
        }
        return try_create_hw_decoder_for(VideoCodec::H265);
    }
    match pref {
        CodecPreference::SoftwareOnly => Ok((
            Box::new(OpenH264Decoder::new()?),
            CodecBackend::OpenH264,
        )),
        CodecPreference::Auto => {
            if let Ok(hw) = try_create_hw_decoder_for(VideoCodec::H264) {
                return Ok(hw);
            }
            Ok((Box::new(OpenH264Decoder::new()?), CodecBackend::OpenH264))
        }
        CodecPreference::HardwareOnly => try_create_hw_decoder_for(VideoCodec::H264),
    }
}

fn try_create_hw_encoder_for(
    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(unused_variables))]
    codec: VideoCodec,
    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(unused_variables))]
    cfg: EncoderConfig,
) -> Result<(Box<dyn VideoEncoder>, CodecBackend), CodecError> {
    #[cfg(target_os = "linux")]
    {
        let enc = VaapiVideoEncoder::new_for(codec, cfg)?;
        Ok((Box::new(enc), CodecBackend::Vaapi))
    }
    #[cfg(target_os = "windows")]
    {
        let enc = MfH264Encoder::new_for(codec, cfg)?;
        Ok((Box::new(enc), CodecBackend::MediaFoundation))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    Err(CodecError::HardwareUnavailable(
        "no hardware video encoder registered for this platform".into(),
    ))
}

fn try_create_hw_decoder_for(
    #[cfg_attr(
        not(any(target_os = "android", target_os = "linux", target_os = "windows")),
        allow(unused_variables)
    )]
    codec: VideoCodec,
) -> Result<(Box<dyn VideoDecoder>, CodecBackend), CodecError> {
    #[cfg(target_os = "android")]
    {
        let dec = MediaCodecVideoDecoder::new_for(codec)?;
        Ok((Box::new(dec), CodecBackend::MediaCodec))
    }
    #[cfg(target_os = "linux")]
    {
        let dec = VaapiVideoDecoder::new_for(codec)?;
        Ok((Box::new(dec), CodecBackend::Vaapi))
    }
    #[cfg(target_os = "windows")]
    {
        let dec = MfH264Decoder::new_for(codec)?;
        Ok((Box::new(dec), CodecBackend::MediaFoundation))
    }
    #[cfg(not(any(target_os = "android", target_os = "linux", target_os = "windows")))]
    Err(CodecError::HardwareUnavailable(
        "no hardware video decoder registered for this platform".into(),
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

/// Pre-warm platform hardware GPU/MFT caches (including a standby primed encoder instance on
/// Windows) while the host is idle so incoming sessions skip both probing and VPU cold start.
#[cfg(feature = "host")]
pub(crate) fn prewarm_host_hw_cache(pref: CodecPreference, video_pref: VideoCodecPreference) {
    #[cfg(target_os = "windows")]
    if pref != CodecPreference::SoftwareOnly {
        let target = host_preferred_video_codec(pref, video_pref);
        mf_codec::prewarm_host_hw_cache(target);
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (pref, video_pref);
}

/// Replenish the standby primed hardware encoder and probe after a session ends.
#[cfg(feature = "host")]
pub(crate) fn replenish_host_hw_cache(pref: CodecPreference, video_pref: VideoCodecPreference) {
    #[cfg(target_os = "windows")]
    if pref != CodecPreference::SoftwareOnly {
        let target = host_preferred_video_codec(pref, video_pref);
        mf_codec::replenish_host_hw_cache(target);
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (pref, video_pref);
}

/// Release cached host GPU/MFT probe handles when the host engine stops.
#[cfg(feature = "host")]
pub(crate) fn clear_host_hw_cache() {
    #[cfg(target_os = "windows")]
    mf_codec::clear_host_hw_cache();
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

/// Pack or slice a single NV12 plane so it satisfies `yuvutils-rs 0.8.3`'s strict buffer size
/// checks (`check_interleaved_chroma_channel` requires `uv_stride == width` and
/// `uv.len() == width * (height / 2)`, and `chunks_exact(y_stride * 2)` requires
/// `y.len() >= y_stride * height`).
///
/// When repacking is required and `scratch` is provided, reuses `scratch`'s capacity to avoid
/// per-frame heap allocations on strided GPU surfaces (e.g. 2048-byte DXVA pitch).
fn prepare_nv12_plane<'a>(
    plane: &'a [u8],
    stride: u32,
    row_width: usize,
    rows: usize,
    require_tight_stride: bool,
    label: &str,
    scratch: Option<&'a mut Vec<u8>>,
) -> Result<(std::borrow::Cow<'a, [u8]>, u32), CodecError> {
    let stride_usize = stride as usize;
    if stride_usize < row_width {
        return Err(CodecError::YuvConversion(format!(
            "NV12 {label} stride ({stride_usize}) smaller than row width ({row_width})"
        )));
    }
    let min_span = (rows - 1)
        .checked_mul(stride_usize)
        .and_then(|v| v.checked_add(row_width))
        .ok_or_else(|| CodecError::YuvConversion(format!("NV12 {label} plane size overflow")))?;
    if plane.len() < min_span {
        return Err(CodecError::BufferTooSmall {
            expected: min_span,
            actual: plane.len(),
        });
    }

    let tight_len = row_width
        .checked_mul(rows)
        .ok_or_else(|| CodecError::YuvConversion(format!("NV12 {label} packed size overflow")))?;

    // Fast zero-copy path when stride already matches tight width (even if trailing padded rows
    // exist, e.g. 1080p surface padded to 1088 macroblock height).
    if stride_usize == row_width {
        return Ok((std::borrow::Cow::Borrowed(&plane[..tight_len]), stride));
    }

    // For luma, `yuvutils-rs` supports strided slices directly as long as all `rows` full-stride
    // rows are present in `plane`.
    if !require_tight_stride
        && let Some(full_strided_len) = stride_usize.checked_mul(rows)
        && plane.len() >= full_strided_len
    {
        return Ok((
            std::borrow::Cow::Borrowed(&plane[..full_strided_len]),
            stride,
        ));
    }

    // Repack visible rows tightly to `row_width * rows` (handles GPU pitch > width such as
    // 256-byte aligned 2048-byte DXVA surfaces, and trimmed final rows from non-zero crop offsets).
    if let Some(buf) = scratch {
        buf.clear();
        buf.reserve(tight_len);
        for r in 0..rows {
            let start = r * stride_usize;
            buf.extend_from_slice(&plane[start..start + row_width]);
        }
        return Ok((std::borrow::Cow::Borrowed(buf.as_slice()), row_width as u32));
    }

    let mut packed = Vec::with_capacity(tight_len);
    for r in 0..rows {
        let start = r * stride_usize;
        packed.extend_from_slice(&plane[start..start + row_width]);
    }
    Ok((std::borrow::Cow::Owned(packed), row_width as u32))
}

/// Convert NV12 (`y` + interleaved `uv`) to tightly packed BGRA using SIMD `yuvutils-rs`.
///
/// Safely handles padded NV12 surfaces (e.g. 1080p decoded into 1088-tall macroblock surfaces
/// and/or 256-byte GPU-aligned strides such as 2048 bytes) despite `yuvutils-rs 0.8.3` requiring
/// exact tightly packed UV planes (`uv_stride == width` and `uv.len() == width * (height / 2)`).
pub fn nv12_to_bgra(
    y: &[u8],
    y_stride: u32,
    uv: &[u8],
    uv_stride: u32,
    width: u32,
    height: u32,
) -> Result<BgraFrame, CodecError> {
    let mut scratch = Vec::new();
    nv12_to_bgra_with_scratch(y, y_stride, uv, uv_stride, width, height, &mut scratch)
}

/// Same as [`nv12_to_bgra`], reusing `uv_scratch` whenever `uv_stride > width` so callers
/// decoding strided GPU textures (e.g. Windows DXVA) avoid a per-frame heap allocation.
pub fn nv12_to_bgra_with_scratch(
    y: &[u8],
    y_stride: u32,
    uv: &[u8],
    uv_stride: u32,
    width: u32,
    height: u32,
    uv_scratch: &mut Vec<u8>,
) -> Result<BgraFrame, CodecError> {
    let w = width & !1;
    let h = height & !1;
    if w == 0 || h == 0 {
        return Err(CodecError::InvalidDimensions { width, height });
    }

    let row_w = w as usize;
    let y_rows = h as usize;
    let uv_rows = y_rows / 2;

    let (y_plane, eff_y_stride) =
        prepare_nv12_plane(y, y_stride, row_w, y_rows, false, "Y", None)?;
    let (uv_plane, eff_uv_stride) =
        prepare_nv12_plane(uv, uv_stride, row_w, uv_rows, true, "UV", Some(uv_scratch))?;

    let bi_planar = YuvBiPlanarImage {
        y_plane: y_plane.as_ref(),
        y_stride: eff_y_stride,
        uv_plane: uv_plane.as_ref(),
        uv_stride: eff_uv_stride,
        width: w,
        height: h,
    };

    let bgra_stride = row_w
        .checked_mul(4)
        .ok_or_else(|| CodecError::YuvConversion("BGRA stride overflow".into()))?;
    let bgra_len = bgra_stride
        .checked_mul(y_rows)
        .ok_or_else(|| CodecError::YuvConversion("BGRA buffer size overflow".into()))?;
    let mut bgra = vec![0u8; bgra_len];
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
    fn nv12_to_bgra_handles_1080p_macroblock_height_and_2048_gpu_pitch() {
        let (w, h) = (1920u32, 1080u32);
        let padded_h = 1088usize;
        let gpu_pitch = 2048usize;
        let bgra_stride = (w as usize) * 4;

        // Paint distinct colors in top-left (green), center (blue), and bottom-right (red)
        // so both row stride packing and final visible scanline (y=1079) are verified.
        let mut src = vec![0u8; bgra_stride * (h as usize)];
        for y in 0..(h as usize) {
            let row = &mut src[y * bgra_stride..(y + 1) * bgra_stride];
            let (pixels, _) = row.as_chunks_mut::<4>();
            for (x, px) in pixels.iter_mut().enumerate() {
                if y < 360 {
                    *px = [30, 200, 40, 255]; // green
                } else if y < 720 && (640..1280).contains(&x) {
                    *px = [210, 40, 30, 255]; // blue
                } else {
                    *px = [30, 40, 210, 255]; // red
                }
            }
        }

        let mut tight_nv12 = Vec::new();
        bgra_to_nv12_packed(&src, bgra_stride, w, h, &mut tight_nv12).unwrap();
        let tight_y_len = (w as usize) * (h as usize);
        let tight_y = &tight_nv12[..tight_y_len];
        let tight_uv = &tight_nv12[tight_y_len..];
        let reference = nv12_to_bgra(tight_y, w, tight_uv, w, w, h).unwrap();

        // Case 1: 1920x1080 padded to 1088 macroblock height with tight 1920 stride
        // (uv.len() == 1920 * 544 != 1920 * 540, which previously failed yuvutils-rs 0.8.3).
        let mut mb_y = vec![0xAAu8; (w as usize) * padded_h];
        mb_y[..tight_y.len()].copy_from_slice(tight_y);
        let mut mb_uv = vec![0x55u8; (w as usize) * (padded_h / 2)];
        mb_uv[..tight_uv.len()].copy_from_slice(tight_uv);
        let out_mb = nv12_to_bgra(&mb_y, w, &mb_uv, w, w, h).unwrap();
        assert_eq!((out_mb.width, out_mb.height), (w, h));
        assert_eq!(out_mb.data, reference.data);

        // Case 2: 1920x1080 padded to 1088 height AND 2048-byte DXVA GPU pitch.
        let mut gpu_y = vec![0xEEu8; gpu_pitch * padded_h];
        for r in 0..(h as usize) {
            let src_row = &tight_y[r * (w as usize)..(r + 1) * (w as usize)];
            gpu_y[r * gpu_pitch..r * gpu_pitch + (w as usize)].copy_from_slice(src_row);
        }
        let mut gpu_uv = vec![0x11u8; gpu_pitch * (padded_h / 2)];
        for r in 0..((h as usize) / 2) {
            let src_row = &tight_uv[r * (w as usize)..(r + 1) * (w as usize)];
            gpu_uv[r * gpu_pitch..r * gpu_pitch + (w as usize)].copy_from_slice(src_row);
        }
        let out_gpu = nv12_to_bgra(&gpu_y, gpu_pitch as u32, &gpu_uv, gpu_pitch as u32, w, h)
            .expect("1080p NV12 with 1088 height and 2048 GPU pitch must succeed");
        assert_eq!((out_gpu.width, out_gpu.height), (w, h));
        assert_eq!(out_gpu.data, reference.data);

        // Spot-check top-left green, center blue, and bottom-right (1919, 1079) red pixels.
        let px_at = |x: usize, y: usize| -> [u8; 4] {
            let off = y * out_gpu.stride + x * 4;
            out_gpu.data[off..off + 4].try_into().unwrap()
        };
        let tl = px_at(0, 0);
        assert!(tl[1] > 170 && tl[0] < 70 && tl[2] < 70, "tl={tl:?}");
        let mid = px_at(960, 540);
        assert!(mid[0] > 170 && mid[1] < 70 && mid[2] < 70, "mid={mid:?}");
        let br = px_at(1919, 1079);
        assert!(br[2] > 170 && br[0] < 70 && br[1] < 70, "br={br:?}");

        // Case 3: Trimmed final-row buffer (e.g. non-zero display aperture OffsetX reaching end of surface).
        let trimmed_y_len = gpu_pitch * ((h as usize) - 1) + (w as usize);
        let trimmed_uv_len = gpu_pitch * (((h as usize) / 2) - 1) + (w as usize);
        let out_trimmed = nv12_to_bgra(
            &gpu_y[..trimmed_y_len],
            gpu_pitch as u32,
            &gpu_uv[..trimmed_uv_len],
            gpu_pitch as u32,
            w,
            h,
        )
        .expect("trimmed final-row strided NV12 must succeed");
        assert_eq!(out_trimmed.data, reference.data);

        // Case 4: Invalid stride or short planes return Err cleanly (never panic).
        assert!(nv12_to_bgra(&gpu_y, w - 2, &gpu_uv, gpu_pitch as u32, w, h).is_err());
        assert!(nv12_to_bgra(&gpu_y, gpu_pitch as u32, &gpu_uv, w - 2, w, h).is_err());
        assert!(
            nv12_to_bgra(&gpu_y[..trimmed_y_len - 1], gpu_pitch as u32, &gpu_uv, gpu_pitch as u32, w, h)
                .is_err()
        );
        assert!(
            nv12_to_bgra(&gpu_y, gpu_pitch as u32, &gpu_uv[..trimmed_uv_len - 1], gpu_pitch as u32, w, h)
                .is_err()
        );

        // Case 5: Scratch buffer reuse avoids reallocating on consecutive strided frames.
        let mut uv_scratch = Vec::new();
        let frame_a = nv12_to_bgra_with_scratch(
            &gpu_y,
            gpu_pitch as u32,
            &gpu_uv,
            gpu_pitch as u32,
            w,
            h,
            &mut uv_scratch,
        )
        .unwrap();
        let cap_after_first = uv_scratch.capacity();
        let ptr_after_first = uv_scratch.as_ptr();
        assert!(cap_after_first >= (w as usize) * ((h as usize) / 2));

        let frame_b = nv12_to_bgra_with_scratch(
            &gpu_y,
            gpu_pitch as u32,
            &gpu_uv,
            gpu_pitch as u32,
            w,
            h,
            &mut uv_scratch,
        )
        .unwrap();
        assert_eq!(frame_a.data, reference.data);
        assert_eq!(frame_b.data, reference.data);
        assert_eq!(uv_scratch.capacity(), cap_after_first);
        assert_eq!(uv_scratch.as_ptr(), ptr_after_first);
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

        // 20 fps cadence (~50ms gap) advances PTS by ~50ms so moderate fps dips keep full quality.
        let (p1, d1) = pts.next_sample_timing(t0 + Duration::from_millis(50));
        assert_eq!(p1, 333_333);
        assert_eq!(d1, 500_000);

        // Sub-4ms priming burst stays strictly monotonic with 4ms floor.
        let (p2, d2) = pts.next_sample_timing(t0 + Duration::from_millis(51));
        assert_eq!(p2, p1 + d1);
        assert_eq!(d2, WallClockPtsTracker::MIN_DELTA_HNS);

        // Sparse/idle pause (10s) is clamped to ~66.7ms ceiling to prevent single-frame VBV spikes.
        let (p3, d3) = pts.next_sample_timing(t0 + Duration::from_secs(10));
        assert_eq!(p3, p2 + d2);
        assert_eq!(d3, WallClockPtsTracker::MAX_DELTA_HNS);

        // Retargeting a pre-primed encoder resets idle wall-clock gap to nominal duration while
        // keeping PTS strictly monotonic across the dummy-prime -> live-session boundary.
        pts.retarget_fps(30.0);
        let (p4, d4) = pts.next_sample_timing(t0 + Duration::from_secs(120));
        assert_eq!(p4, p3 + d3);
        assert_eq!(d4, 333_333);
    }

    #[test]
    fn video_codec_negotiation_prefers_h265_only_when_both_sides_support_and_allow_it() {
        let both = [VideoCodec::H265, VideoCodec::H264];
        let h264_only = [VideoCodec::H264];

        assert_eq!(
            negotiate_video_codec(&both, CodecPreference::Auto, VideoCodecPreference::Auto, true),
            VideoCodec::H265
        );
        assert_eq!(
            negotiate_video_codec(
                &both,
                CodecPreference::Auto,
                VideoCodecPreference::H264Only,
                true
            ),
            VideoCodec::H264
        );
        assert_eq!(
            negotiate_video_codec(
                &both,
                CodecPreference::SoftwareOnly,
                VideoCodecPreference::Auto,
                true
            ),
            VideoCodec::H264
        );
        assert_eq!(
            negotiate_video_codec(&both, CodecPreference::Auto, VideoCodecPreference::Auto, false),
            VideoCodec::H264
        );
        assert_eq!(
            negotiate_video_codec(
                &h264_only,
                CodecPreference::Auto,
                VideoCodecPreference::Auto,
                true
            ),
            VideoCodec::H264
        );
        assert_eq!(
            negotiate_video_codec(&[], CodecPreference::Auto, VideoCodecPreference::Auto, true),
            VideoCodec::H264
        );
    }
}
