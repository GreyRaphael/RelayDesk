#[cfg(target_os = "windows")]
mod ffmpeg_codec;
#[cfg(any(target_os = "android", test))]
mod mediacodec_codec;
#[cfg(target_os = "windows")]
pub(crate) mod mf_codec;
mod annex_b;
mod openh264_codec;
#[cfg(target_os = "linux")]
mod vaapi_codec;
mod yuv;

pub(crate) use annex_b::{align_even, is_h264_idr_annex_b};
#[cfg(any(target_os = "windows", test))]
pub(crate) use annex_b::{
    AnnexBParamSetInjector, WallClockPtsTracker, recommended_mf_output_buf_size,
};
#[cfg(any(target_os = "android", test))]
pub(crate) use annex_b::{patch_hevc_annex_b_zero_reorder, split_annex_b_nals};
#[cfg(test)]
use annex_b::{HevcBitReader, patch_hevc_nal_zero_reorder, push_nal_with_start_code, unescape_rbsp};
pub use yuv::{bgra_to_nv12_packed, nv12_to_bgra, nv12_to_bgra_with_scratch};
#[cfg(target_os = "windows")]
pub(crate) use yuv::{Yuv420Planes, Yuv420Scratch, yuv420_to_bgra_planes};

#[cfg(target_os = "windows")]
pub use ffmpeg_codec::FfmpegVideoDecoder;
#[cfg(target_os = "android")]
pub use mediacodec_codec::MediaCodecVideoDecoder;
#[cfg(target_os = "windows")]
pub use mf_codec::MfVideoEncoder;
#[cfg(any(not(target_os = "windows"), test))]
pub use openh264_codec::OpenH264Decoder;
pub use openh264_codec::OpenH264Encoder;
pub use relaydesk_proto::VideoCodec;
#[cfg(target_os = "linux")]
pub use vaapi_codec::{VaapiVideoDecoder, VaapiVideoEncoder};

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CodecError {
    #[error("invalid frame dimensions: {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },

    #[error("BGRA buffer too small: expected at least {expected} bytes, got {actual}")]
    BufferTooSmall { expected: usize, actual: usize },

    #[error("YUV conversion failed: {0}")]
    YuvConversion(String),

    #[error("video codec error: {0}")]
    H264(String),

    #[error("hardware codec unavailable: {0}")]
    HardwareUnavailable(String),
}

/// Steady-state minimum QP floor used by Windows Media Foundation H.264 encoders so complex
/// desktops avoid wasteful near-lossless spikes while converging razor-sharp text clarity.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) const STEADY_MIN_QP: u32 = 22;

/// Optional `CODECAPI_AVEncVideoMinQP` for Windows Media Foundation hardware encoders.
///
/// Verified on Glenfly Arise1020 (`AriseMFT_H265Encoder_64.dll`): explicitly setting `MinQP` on
/// H.265 hijacks CBR into a near-CQP mode that spikes to 25–35 Mbps during fast scrolling, whereas
/// omitting `MinQP` keeps strict CBR tracking (`1.4–3.0 Mbps` at `1.5–4.0 Mbps` targets, ~40 dB
/// PSNR). Keep `STEADY_MIN_QP` only on H.264 where hardware CBR remains bounded.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) const fn mf_encoder_min_qp(codec: VideoCodec) -> Option<u32> {
    match codec {
        VideoCodec::H264 => Some(STEADY_MIN_QP),
        VideoCodec::H265 => None,
    }
}

/// Host-side screen encoding mode (desktop hosts only).
/// Eliminates invalid "H.265 software encode" states since all hosts encode H.265 on hardware only.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostEncodeMode {
    /// Prefer hardware H.265 -> hardware H.264 -> software OpenH264 H.264.
    #[default]
    Auto,
    /// Force H.264 (prefer hardware H.264 -> software OpenH264).
    H264Only,
    /// Force software OpenH264 H.264 CPU encoding.
    SoftwareOnly,
}

impl HostEncodeMode {
    pub const fn to_encoder_prefs(self) -> (CodecPreference, VideoCodecPreference) {
        match self {
            Self::Auto => (CodecPreference::Auto, VideoCodecPreference::Auto),
            Self::H264Only => (CodecPreference::Auto, VideoCodecPreference::H264Only),
            Self::SoftwareOnly => (CodecPreference::SoftwareOnly, VideoCodecPreference::H264Only),
        }
    }
}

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

/// User preference for hardware vs software decoding.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodecPreference {
    /// Prefer platform hardware codec (MediaFoundation on Windows, VA-API on Linux)
    /// and transparently fall back to OpenH264 software when unavailable.
    #[default]
    Auto,
    /// Require hardware codec; fail if unavailable.
    HardwareOnly,
    /// Always use software decoding (FFmpeg on Windows, OpenH264 elsewhere).
    SoftwareOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodecBackend {
    OpenH264,
    Vaapi,
    MediaFoundation,
    MediaCodec,
    FfmpegD3d11va,
    FfmpegDxva2,
    FfmpegSoftware,
}

impl CodecBackend {
    pub const fn label(self) -> &'static str {
        match self {
            Self::OpenH264 => "SW: OpenH264",
            Self::Vaapi => "HW: VA-API",
            Self::MediaFoundation => "HW: MediaFoundation",
            Self::MediaCodec => "HW: MediaCodec",
            Self::FfmpegD3d11va => "HW: FFmpeg D3D11VA",
            Self::FfmpegDxva2 => "HW: FFmpeg DXVA2",
            Self::FfmpegSoftware => "SW: FFmpeg",
        }
    }

    pub const fn is_software(self) -> bool {
        matches!(self, Self::OpenH264 | Self::FfmpegSoftware)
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

    /// Report the active backend if it may switch dynamically at runtime (e.g. FFmpeg falling
    /// back from D3D11VA/DXVA2 to software on unsupported stream profiles).
    fn active_backend(&self) -> Option<CodecBackend> {
        None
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
        ffmpeg_codec::supports_hw_h265_decoder()
    }
    #[cfg(not(any(target_os = "android", target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

/// Process-wide latch set once a hardware H.265 encoder proves unreliable via behavioral checks
/// (for example ignoring standard `ForceKeyFrame` or sustaining runaway CBR overshoot). Checked
/// by [`supports_hw_h265_encoder`] and [`try_create_hw_encoder_for`] so negotiation and standby
/// pre-warming fall back cleanly to H.264 without any GPU vendor name hardcoding.
static HW_H265_ENCODER_UNRELIABLE: AtomicBool = AtomicBool::new(false);
static HW_H265_ENCODER_UNRELIABLE_REASON: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Mark this host's hardware H.265 encoder unreliable for the rest of the process lifetime so
/// active/future sessions and standby pre-warming stay on H.264.
#[cfg(feature = "host")]
pub(crate) fn mark_hw_h265_encoder_unreliable(reason: &str) {
    let _ = HW_H265_ENCODER_UNRELIABLE_REASON.set(reason.to_owned());
    if !HW_H265_ENCODER_UNRELIABLE.swap(true, Ordering::AcqRel) {
        tracing::warn!(
            reason,
            "disabling hardware H.265 encoder for this process; falling back to H.264"
        );
    }
}

/// Returns the reason hardware H.265 encoding was disabled for this process, if any.
pub fn hw_h265_encoder_unreliable_reason() -> Option<&'static str> {
    HW_H265_ENCODER_UNRELIABLE_REASON.get().map(String::as_str)
}

/// Returns `true` if a behavioral check has disabled hardware H.265 encoding for this process.
pub(crate) fn is_hw_h265_encoder_marked_unreliable() -> bool {
    HW_H265_ENCODER_UNRELIABLE.load(Ordering::Acquire)
}

/// Probe whether this platform has a working hardware H.264 encoder.
pub fn supports_hw_h264_encoder() -> bool {
    #[cfg(target_os = "linux")]
    {
        vaapi_codec::supports_hw_h264_encoder()
    }
    #[cfg(target_os = "windows")]
    {
        mf_codec::supports_hw_h264_encoder()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        false
    }
}

/// Snapshot of local host encoding capabilities and runtime degradation status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEncodeCaps {
    pub hw_name: Option<&'static str>,
    pub hw_h264: bool,
    pub hw_h265: bool,
    pub hw_h265_degraded: bool,
    pub hw_h265_degraded_reason: Option<&'static str>,
}

/// Snapshot of local viewer decoding capabilities across hardware and software backends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalDecodeCaps {
    pub missing_dll_error: Option<String>,
    pub hw_h265_backend: Option<CodecBackend>,
    pub hw_h264_backend: Option<CodecBackend>,
    pub sw_h265_backend: Option<CodecBackend>,
    pub sw_h264_backend: Option<CodecBackend>,
}

/// Combined local encoding and decoding capability snapshot for UI transparency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalCodecCapabilities {
    pub encode: Option<LocalEncodeCaps>,
    pub decode: LocalDecodeCaps,
}

/// Probe local hardware/software encoding and decoding capabilities (cached via `OnceLock`).
pub fn probe_local_capabilities() -> LocalCodecCapabilities {
    #[cfg(target_os = "windows")]
    let encode = {
        let hw_h264 = supports_hw_h264_encoder();
        let hw_h265_degraded = is_hw_h265_encoder_marked_unreliable();
        let hw_h265 = supports_hw_h265_encoder();
        let hw_name = (hw_h264 || hw_h265 || hw_h265_degraded).then_some("MediaFoundation");
        Some(LocalEncodeCaps {
            hw_name,
            hw_h264,
            hw_h265,
            hw_h265_degraded,
            hw_h265_degraded_reason: hw_h265_encoder_unreliable_reason(),
        })
    };
    #[cfg(target_os = "linux")]
    let encode = {
        let hw_h264 = supports_hw_h264_encoder();
        let hw_h265_degraded = is_hw_h265_encoder_marked_unreliable();
        let hw_h265 = supports_hw_h265_encoder();
        let hw_name = (hw_h264 || hw_h265 || hw_h265_degraded).then_some("VA-API");
        Some(LocalEncodeCaps {
            hw_name,
            hw_h264,
            hw_h265,
            hw_h265_degraded,
            hw_h265_degraded_reason: hw_h265_encoder_unreliable_reason(),
        })
    };
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    let encode = None;

    #[cfg(target_os = "windows")]
    let decode = {
        if let Some(err) = ffmpeg_codec::dll_error() {
            LocalDecodeCaps {
                missing_dll_error: Some(err),
                hw_h265_backend: None,
                hw_h264_backend: None,
                sw_h265_backend: None,
                sw_h264_backend: None,
            }
        } else {
            LocalDecodeCaps {
                missing_dll_error: None,
                hw_h265_backend: ffmpeg_codec::probe_hw_backend(VideoCodec::H265),
                hw_h264_backend: ffmpeg_codec::probe_hw_backend(VideoCodec::H264),
                sw_h265_backend: Some(CodecBackend::FfmpegSoftware),
                sw_h264_backend: Some(CodecBackend::FfmpegSoftware),
            }
        }
    };
    #[cfg(target_os = "linux")]
    let decode = LocalDecodeCaps {
        missing_dll_error: None,
        hw_h265_backend: vaapi_codec::supports_hw_h265_decoder().then_some(CodecBackend::Vaapi),
        hw_h264_backend: vaapi_codec::supports_hw_h264_decoder().then_some(CodecBackend::Vaapi),
        sw_h265_backend: None,
        sw_h264_backend: Some(CodecBackend::OpenH264),
    };
    #[cfg(target_os = "android")]
    let decode = LocalDecodeCaps {
        missing_dll_error: None,
        hw_h265_backend: mediacodec_codec::supports_hw_h265_decoder()
            .then_some(CodecBackend::MediaCodec),
        hw_h264_backend: mediacodec_codec::supports_hw_h264_decoder()
            .then_some(CodecBackend::MediaCodec),
        sw_h265_backend: None,
        sw_h264_backend: Some(CodecBackend::OpenH264),
    };
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "android")))]
    let decode = LocalDecodeCaps {
        missing_dll_error: None,
        hw_h265_backend: None,
        hw_h264_backend: None,
        sw_h265_backend: None,
        sw_h264_backend: Some(CodecBackend::OpenH264),
    };

    LocalCodecCapabilities { encode, decode }
}

/// Probe whether this platform has a working, reliable hardware H.265 (HEVC) encoder.
pub fn supports_hw_h265_encoder() -> bool {
    if is_hw_h265_encoder_marked_unreliable() {
        return false;
    }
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
    #[cfg(target_os = "windows")]
    {
        if video_pref == VideoCodecPreference::H264Only {
            return vec![VideoCodec::H264];
        }
        let allow_h265 = match pref {
            CodecPreference::HardwareOnly => supports_hw_h265_decoder(),
            CodecPreference::Auto | CodecPreference::SoftwareOnly => {
                ffmpeg_codec::is_dll_available()
            }
        };
        if allow_h265 {
            vec![VideoCodec::H265, VideoCodec::H264]
        } else {
            vec![VideoCodec::H264]
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if pref != CodecPreference::SoftwareOnly
            && video_pref == VideoCodecPreference::Auto
            && supports_hw_h265_decoder()
        {
            vec![VideoCodec::H265, VideoCodec::H264]
        } else {
            vec![VideoCodec::H264]
        }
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

/// Create the best available CPU software H.264 decoder on non-Windows platforms.
#[cfg(not(target_os = "windows"))]
pub(crate) fn create_software_h264_decoder()
-> Result<(Box<dyn VideoDecoder>, CodecBackend), CodecError> {
    Ok((Box::new(OpenH264Decoder::new()?), CodecBackend::OpenH264))
}

/// Create the best available decoder for `codec` according to `pref`.
/// On Windows, decoding exclusively uses `relaydesk_ffdec.dll` (no MF or OpenH264 fallback).
pub fn create_decoder_for(
    codec: VideoCodec,
    pref: CodecPreference,
) -> Result<(Box<dyn VideoDecoder>, CodecBackend), CodecError> {
    #[cfg(target_os = "windows")]
    {
        let (dec, backend) = FfmpegVideoDecoder::new(codec, pref)?;
        Ok((Box::new(dec), backend))
    }
    #[cfg(not(target_os = "windows"))]
    {
        if codec == VideoCodec::H265 {
            if pref == CodecPreference::SoftwareOnly {
                return Err(CodecError::HardwareUnavailable(
                    "software H.265 decoder is not available; use H.264".into(),
                ));
            }
            return try_create_hw_decoder_for(VideoCodec::H265);
        }
        match pref {
            CodecPreference::SoftwareOnly => create_software_h264_decoder(),
            CodecPreference::Auto => {
                if let Ok(hw) = try_create_hw_decoder_for(VideoCodec::H264) {
                    return Ok(hw);
                }
                create_software_h264_decoder()
            }
            CodecPreference::HardwareOnly => try_create_hw_decoder_for(VideoCodec::H264),
        }
    }
}

fn try_create_hw_encoder_for(
    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(unused_variables))]
    codec: VideoCodec,
    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(unused_variables))]
    cfg: EncoderConfig,
) -> Result<(Box<dyn VideoEncoder>, CodecBackend), CodecError> {
    if codec == VideoCodec::H265 && is_hw_h265_encoder_marked_unreliable() {
        return Err(CodecError::HardwareUnavailable(
            "hardware H.265 encoder disabled after behavioral check failure".into(),
        ));
    }
    #[cfg(target_os = "linux")]
    {
        let enc = VaapiVideoEncoder::new_for(codec, cfg)?;
        Ok((Box::new(enc), CodecBackend::Vaapi))
    }
    #[cfg(target_os = "windows")]
    {
        let enc = MfVideoEncoder::new_for(codec, cfg)?;
        Ok((Box::new(enc), CodecBackend::MediaFoundation))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    Err(CodecError::HardwareUnavailable(
        "no hardware video encoder registered for this platform".into(),
    ))
}

#[cfg(not(target_os = "windows"))]
fn try_create_hw_decoder_for(
    #[cfg_attr(
        not(any(target_os = "android", target_os = "linux")),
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
    #[cfg(not(any(target_os = "android", target_os = "linux")))]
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

/// Last video codec negotiated/active on this host (`0 = unset`, `1 = H.264`, `2 = H.265`).
/// Used when replenishing standby HW pre-warming so a viewer consistently using H.264 does not
/// pay a cold-start penalty on every reconnect.
#[cfg(feature = "host")]
static LAST_NEGOTIATED_HOST_CODEC: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(0);

#[cfg(feature = "host")]
pub(crate) fn record_last_negotiated_host_codec(codec: VideoCodec) {
    let encoded = match codec {
        VideoCodec::H264 => 1,
        VideoCodec::H265 => 2,
    };
    LAST_NEGOTIATED_HOST_CODEC.store(encoded, Ordering::Release);
}

#[cfg(all(feature = "host", target_os = "windows"))]
fn last_negotiated_host_codec() -> Option<VideoCodec> {
    match LAST_NEGOTIATED_HOST_CODEC.load(Ordering::Acquire) {
        1 => Some(VideoCodec::H264),
        2 => Some(VideoCodec::H265),
        _ => None,
    }
}

/// Choose which codec to pre-warm on an idle host after a session ends: respects global host
/// preferences and H.265 hardware availability, while following the last negotiated codec so
/// viewers pinned to H.264 reuse a pre-primed H.264 encoder across reconnects.
#[cfg(any(feature = "host", test))]
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn resolve_standby_prewarm_codec(
    pref: CodecPreference,
    video_pref: VideoCodecPreference,
    last_negotiated: Option<VideoCodec>,
    host_has_hw_h265: bool,
) -> VideoCodec {
    if pref == CodecPreference::SoftwareOnly
        || video_pref == VideoCodecPreference::H264Only
        || !host_has_hw_h265
    {
        return VideoCodec::H264;
    }
    match last_negotiated {
        Some(VideoCodec::H264) => VideoCodec::H264,
        _ => VideoCodec::H265,
    }
}

/// Pre-warm platform hardware GPU/MFT caches (including a standby primed encoder instance on
/// Windows) while the host is idle so incoming sessions skip both probing and VPU cold start.
#[cfg(feature = "host")]
pub(crate) fn prewarm_host_hw_cache(pref: CodecPreference, video_pref: VideoCodecPreference) {
    #[cfg(target_os = "windows")]
    if pref != CodecPreference::SoftwareOnly {
        let target = resolve_standby_prewarm_codec(
            pref,
            video_pref,
            last_negotiated_host_codec(),
            supports_hw_h265_encoder(),
        );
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
        let target = resolve_standby_prewarm_codec(
            pref,
            video_pref,
            last_negotiated_host_codec(),
            supports_hw_h265_encoder(),
        );
        mf_codec::replenish_host_hw_cache(target);
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (pref, video_pref);
}

/// Release cached host GPU/MFT probe handles when the host engine stops.
#[cfg(feature = "host")]
pub(crate) fn clear_host_hw_cache() {
    LAST_NEGOTIATED_HOST_CODEC.store(0, Ordering::Release);
    #[cfg(target_os = "windows")]
    mf_codec::clear_host_hw_cache();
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
    fn factory_auto_selects_working_codec_and_software_only_uses_software_backend() {
        let (_, sw_enc) = create_encoder(EncoderConfig {
            preference: CodecPreference::SoftwareOnly,
            ..Default::default()
        })
        .unwrap();
        let (_, sw_dec) = create_decoder(CodecPreference::SoftwareOnly).unwrap();
        assert_eq!(sw_enc, CodecBackend::OpenH264);
        assert!(sw_dec.is_software());
        #[cfg(target_os = "windows")]
        assert_eq!(sw_dec, CodecBackend::FfmpegSoftware);
        #[cfg(not(target_os = "windows"))]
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
                | CodecBackend::MediaCodec
                | CodecBackend::FfmpegD3d11va
                | CodecBackend::FfmpegDxva2
                | CodecBackend::FfmpegSoftware
        ));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_ffmpeg_missing_dll_fails_without_fallback() {
        let missing = std::path::Path::new("Z:\\__nonexistent__\\relaydesk_ffdec.dll");
        let err = ffmpeg_codec::load_api_from_path(missing)
            .err()
            .expect("missing relaydesk_ffdec.dll must return Err");
        assert!(
            err.contains("未找到"),
            "unexpected missing-DLL error message: {err}"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_ffmpeg_decodes_h264_and_h265_auto_and_sw() {
        let make_green = |w: u32, h: u32| -> BgraFrame {
            let stride = (w as usize) * 4;
            let mut data = vec![0u8; stride * (h as usize)];
            let (chunks, _) = data.as_chunks_mut::<4>();
            for px in chunks {
                *px = [30, 200, 40, 255];
            }
            BgraFrame {
                width: w,
                height: h,
                stride,
                data,
            }
        };
        let assert_green = |f: &BgraFrame| {
            let mid = (f.height as usize / 2) * f.stride + (f.width as usize / 2) * 4;
            let px = &f.data[mid..mid + 4];
            assert!(
                px[1] > 160 && px[0] < 80 && px[2] < 80,
                "expected green center pixel, got BGRA={px:?}"
            );
        };

        // 1. H.264 from OpenH264 -> FFmpeg Auto & SoftwareOnly
        let frame = make_green(640, 360);
        let mut h264_enc = OpenH264Encoder::new(EncoderConfig {
            preference: CodecPreference::SoftwareOnly,
            skip_identical_frames: false,
            ..Default::default()
        });
        let h264_pkt = h264_enc.encode(&frame, true).unwrap().unwrap();
        for pref in [CodecPreference::Auto, CodecPreference::SoftwareOnly] {
            let (mut dec, backend) = create_decoder_for(VideoCodec::H264, pref).unwrap();
            let decoded = dec.decode(&h264_pkt.data).unwrap().expect("H.264 frame decoded");
            assert_eq!((decoded.width, decoded.height), (640, 360));
            assert_green(&decoded);
            eprintln!("H.264 pref={pref:?} -> initial={} active={:?}", backend.label(), dec.active_backend());
        }

        // 2. H.264 & H.265 from MediaFoundation HW encoder (when present on host GPU)
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            let Ok(mut mf_enc) = MfVideoEncoder::new_for(
                codec,
                EncoderConfig {
                    bitrate_bps: 2_000_000,
                    max_fps: 30.0,
                    skip_identical_frames: false,
                    preference: CodecPreference::HardwareOnly,
                },
            ) else {
                eprintln!("skipping MF {codec:?} encode->FFmpeg decode (no HW encoder)");
                continue;
            };
            let pkt = mf_enc.encode(&frame, true).unwrap().expect("MF IDR emitted");
            for pref in [CodecPreference::Auto, CodecPreference::SoftwareOnly] {
                let (mut dec, backend) = create_decoder_for(codec, pref).unwrap();
                let mut decoded = dec.decode(&pkt.data).unwrap();
                if decoded.is_none() {
                    let pkt2 = mf_enc.encode(&frame, false).unwrap();
                    if let Some(p2) = pkt2 {
                        decoded = dec.decode(&p2.data).unwrap();
                    }
                }
                let decoded = decoded.expect("MF stream decoded by FFmpeg");
                assert_eq!((decoded.width, decoded.height), (640, 360));
                assert_green(&decoded);
                eprintln!(
                    "MF {codec:?} pref={pref:?} -> initial={} active={:?}",
                    backend.label(),
                    dec.active_backend()
                );
            }
        }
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

    #[test]
    fn annex_b_hevc_glenfly_empty_stubs_are_rejected_and_param_sets_are_extracted() {
        // Exact 77-byte VPS(29B) + SPS(37B) + PPS(11B) observed from Glenfly MFT H.265.
        let vps_sps_pps: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x00, 0x00, 0x03,
            0x00, 0x00, 0x30, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x96, 0x14, 0xa5, 0x02,
            0x40, // VPS (29 B)
            0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x01, 0x00, 0x00, 0x03, 0x00, 0x00, 0x30,
            0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x96, 0xa0, 0x03, 0xc0, 0x80, 0x11, 0x07,
            0xcb, 0x94, 0x52, 0x96, 0x49, 0x08, 0x42, 0x4b, 0xa2, // SPS (37 B)
            0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xc1, 0x71, 0x81, 0x98, 0x88, // PPS (11 B)
        ];
        assert_eq!(vps_sps_pps.len(), 77);

        // Exp1_2A Frame 0: VPS+SPS+PPS + empty 6-byte IDR_N_LP(20) header-only stub.
        let mut empty_idr_frame = vps_sps_pps.clone();
        empty_idr_frame.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x28, 0x01]);
        assert_eq!(empty_idr_frame.len(), 83);

        let mut injector = AnnexBParamSetInjector::default();
        let (_, is_kf, summary) = injector.process_packet(VideoCodec::H265, true, empty_idr_frame);
        assert!(!summary.has_vcl_slice);
        assert!(!summary.has_keyframe_slice);
        assert!(summary.has_param_sets);
        assert!(!is_kf, "empty 6-byte IDR stub must never count as a keyframe");
        // VPS(29->28B) + SPS(37->36B) + PPS(11B) = 75B after patching reorder=4 -> 0.
        assert_eq!(injector.cached_param_sets_len(), 75);

        // Exp1_2A Frame 1: exact 6-byte empty TRAIL_R(1) stub.
        let empty_trail = vec![0x00, 0x00, 0x00, 0x01, 0x02, 0x01];
        let (_, is_kf2, summary2) = injector.process_packet(VideoCodec::H265, false, empty_trail);
        assert!(!summary2.has_vcl_slice);
        assert!(!is_kf2);
    }

    #[test]
    fn hevc_vps_sps_zero_reorder_patcher_rewrites_glenfly_param_sets_bit_exactly() {
        let orig_vps: Vec<u8> = vec![
            0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x00, 0x00, 0x03, 0x00, 0x00, 0x30, 0x00,
            0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x96, 0x14, 0xa5, 0x02, 0x40,
        ];
        let orig_sps: Vec<u8> = vec![
            0x42, 0x01, 0x01, 0x01, 0x00, 0x00, 0x03, 0x00, 0x00, 0x30, 0x00, 0x00, 0x03, 0x00,
            0x00, 0x03, 0x00, 0x96, 0xa0, 0x03, 0xc0, 0x80, 0x11, 0x07, 0xcb, 0x94, 0x52, 0x96,
            0x49, 0x08, 0x42, 0x4b, 0xa2,
        ];
        let orig_pps: Vec<u8> = vec![0x44, 0x01, 0xc1, 0x71, 0x81, 0x98, 0x88];

        let patched_vps = patch_hevc_nal_zero_reorder(&orig_vps)
            .expect("Glenfly VPS with max_num_reorder_pics=4 must be patched");
        let patched_sps = patch_hevc_nal_zero_reorder(&orig_sps)
            .expect("Glenfly SPS with max_num_reorder_pics=4 must be patched");

        // Idempotent: already-zero VPS/SPS must return None (zero-alloc no-op).
        assert!(patch_hevc_nal_zero_reorder(&patched_vps).is_none());
        assert!(patch_hevc_nal_zero_reorder(&patched_sps).is_none());
        assert!(patch_hevc_nal_zero_reorder(&orig_pps).is_none());

        // Re-parse patched SPS completely to verify every field including width/height/crop/RPS.
        let rbsp = unescape_rbsp(&patched_sps[2..]);
        let mut br = HevcBitReader::new(&rbsp);
        assert_eq!(br.read_bits(4), Some(0)); // vps_id
        assert_eq!(br.read_bits(3), Some(0)); // max_sub_layers_minus1
        assert_eq!(br.read_bits(1), Some(1)); // temporal_id_nesting
        assert_eq!(br.read_bits(2), Some(0)); // profile_space
        assert_eq!(br.read_bits(1), Some(0)); // tier
        assert_eq!(br.read_bits(5), Some(1)); // Main profile
        assert_eq!(br.read_bits(32), Some(0)); // compat
        assert_eq!(br.read_bits(32), Some(0x3000_0000)); // constraint hi
        assert_eq!(br.read_bits(16), Some(0)); // constraint lo
        assert_eq!(br.read_bits(8), Some(150)); // level 5.0
        assert_eq!(br.read_ue(), Some(0)); // sps_id
        assert_eq!(br.read_ue(), Some(1)); // 4:2:0
        assert_eq!(br.read_ue(), Some(1920));
        assert_eq!(br.read_ue(), Some(1088));
        assert_eq!(br.read_bits(1), Some(1)); // conformance_window
        assert_eq!(
            (br.read_ue(), br.read_ue(), br.read_ue(), br.read_ue()),
            (Some(0), Some(0), Some(0), Some(4))
        );
        assert_eq!(br.read_ue(), Some(0)); // bit_depth_luma_minus8
        assert_eq!(br.read_ue(), Some(0)); // bit_depth_chroma_minus8
        assert_eq!(br.read_ue(), Some(4)); // log2_max_poc_lsb_minus4
        assert_eq!(br.read_bits(1), Some(0)); // sub_layer_ordering_info_present
        assert_eq!(br.read_ue(), Some(4)); // max_dec_pic_buffering_minus1 preserved
        assert_eq!(br.read_ue(), Some(0)); // max_num_reorder_pics == 0!
        assert_eq!(br.read_ue(), Some(0)); // max_latency_increase_plus1 == 0!
        // Verify trailing syntax (CTU sizes + RPS) stayed intact after bit shift.
        assert_eq!(br.read_ue(), Some(0));
        assert_eq!(br.read_ue(), Some(3));
        assert_eq!(br.read_ue(), Some(0));
        assert_eq!(br.read_ue(), Some(3));
        assert_eq!(br.read_ue(), Some(3));
        assert_eq!(br.read_ue(), Some(3));
        assert_eq!(
            (br.read_bits(1), br.read_bits(1), br.read_bits(1), br.read_bits(1)),
            (Some(0), Some(0), Some(1), Some(0))
        );
        assert_eq!(br.read_ue(), Some(1)); // num_short_term_ref_pic_sets
        assert_eq!(br.read_ue(), Some(1)); // num_negative_pics
        assert_eq!(br.read_ue(), Some(0)); // num_positive_pics

        // End-to-end through AnnexBParamSetInjector: frame 0 gets patched inline AND cached,
        // frame 1 bare IDR receives the patched 75-byte VPS+SPS+PPS prefix.
        let mut frame0 = Vec::new();
        push_nal_with_start_code(&mut frame0, &orig_vps);
        push_nal_with_start_code(&mut frame0, &orig_sps);
        push_nal_with_start_code(&mut frame0, &orig_pps);
        let idr_slice = [0x00, 0x00, 0x00, 0x01, 0x28, 0x01, 0xAA, 0xBB, 0xCC];
        frame0.extend_from_slice(&idr_slice);

        let mut injector = AnnexBParamSetInjector::default();
        let (out0, kf0, _) = injector.process_packet(VideoCodec::H265, false, frame0);
        assert!(kf0);
        assert!(patch_hevc_annex_b_zero_reorder(&out0).is_none());
        assert!(out0.ends_with(&idr_slice));
        assert_eq!(injector.cached_param_sets_len(), 75);

        let (out1, kf1, _) = injector.process_packet(VideoCodec::H265, false, idr_slice.to_vec());
        assert!(kf1);
        assert!(patch_hevc_annex_b_zero_reorder(&out1).is_none());
        assert_eq!(out1.len(), 75 + idr_slice.len());
        assert!(out1.ends_with(&idr_slice));
    }

    #[test]
    fn annex_b_hevc_keyframe_detection_and_param_set_prepend_deduplicates_cleanly() {
        let vps_sps_pps = vec![
            0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01, // VPS
            0x00, 0x00, 0x00, 0x01, 0x42, 0x01, 0x01, 0x01, // SPS
            0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xc1, 0x71, // PPS
        ];
        // Frame 0 with inline VPS+SPS+PPS + real IDR_N_LP(20) payload, but CleanPoint=0 (Glenfly).
        let mut frame0 = vps_sps_pps.clone();
        frame0.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x28, 0x01, 0xAA, 0xBB, 0xCC]);

        let mut injector = AnnexBParamSetInjector::default();
        let (out0, kf0, sum0) = injector.process_packet(VideoCodec::H265, false, frame0.clone());
        assert!(kf0, "IDR_N_LP(20) must be detected even when CleanPoint=0");
        assert!(sum0.has_vcl_slice && sum0.has_param_sets);
        assert_eq!(out0, frame0, "must not duplicate inline VPS+SPS+PPS on frame 0");
        assert!(injector.has_cached_param_sets());

        // Frame 1: bare forced IDR_N_LP(20) without VPS/SPS/PPS (Glenfly GOP=1 output).
        let bare_idr = vec![0x00, 0x00, 0x00, 0x01, 0x28, 0x01, 0xDE, 0xAD, 0xBE, 0xEF];
        let (out1, kf1, sum1) = injector.process_packet(VideoCodec::H265, false, bare_idr.clone());
        assert!(kf1);
        assert!(sum1.has_keyframe_slice && !sum1.has_param_sets);
        let mut expected1 = vps_sps_pps.clone();
        expected1.extend_from_slice(&bare_idr);
        assert_eq!(out1, expected1, "bare H.265 IDR must have cached VPS+SPS+PPS prepended");

        // Frame 2: CRA_NUT(21) with 3-byte start code also counts as keyframe and gets prepended.
        let bare_cra = vec![0x00, 0x00, 0x01, 0x2A, 0x01, 0x55, 0x66];
        let (out2, kf2, _) = injector.process_packet(VideoCodec::H265, false, bare_cra.clone());
        assert!(kf2);
        assert!(out2.starts_with(&vps_sps_pps));
        assert!(out2.ends_with(&bare_cra));

        // Frame 3: normal TRAIL_R(1) P-frame stays untouched (no parameter set prepend).
        let p_frame = vec![0x00, 0x00, 0x00, 0x01, 0x02, 0x01, 0x11, 0x22, 0x33];
        let (out3, kf3, sum3) = injector.process_packet(VideoCodec::H265, false, p_frame.clone());
        assert!(!kf3);
        assert!(sum3.has_vcl_slice);
        assert_eq!(out3, p_frame);
    }

    #[test]
    fn annex_b_h264_keyframe_detection_and_sps_pps_prepend() {
        let sps_pps = vec![
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x28, // SPS (7)
            0x00, 0x00, 0x00, 0x01, 0x68, 0xEE, 0x3C, 0x80, // PPS (8)
        ];
        let mut frame0 = sps_pps.clone();
        frame0.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84]); // IDR (5)

        let mut injector = AnnexBParamSetInjector::default();
        let (out0, kf0, _) = injector.process_packet(VideoCodec::H264, false, frame0.clone());
        assert!(kf0);
        assert_eq!(out0, frame0);

        let bare_idr = vec![0x00, 0x00, 0x00, 0x01, 0x65, 0x99, 0xAA];
        let (out1, kf1, _) = injector.process_packet(VideoCodec::H264, false, bare_idr.clone());
        assert!(kf1);
        assert!(out1.starts_with(&sps_pps));
        assert!(out1.ends_with(&bare_idr));

        let p_frame = vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x01];
        let (out2, kf2, sum2) = injector.process_packet(VideoCodec::H264, false, p_frame.clone());
        assert!(!kf2 && sum2.has_vcl_slice);
        assert_eq!(out2, p_frame);

        let empty_idr_stub = vec![0x00, 0x00, 0x00, 0x01, 0x65];
        let (_, kf_stub, sum_stub) =
            injector.process_packet(VideoCodec::H264, true, empty_idr_stub);
        assert!(!kf_stub && !sum_stub.has_vcl_slice);
    }

    #[test]
    fn recommended_mf_output_buf_size_scales_safely_for_1080p_and_4k() {
        assert_eq!(recommended_mf_output_buf_size(0, 1280, 720), 2 * 1024 * 1024);
        assert_eq!(recommended_mf_output_buf_size(0, 1920, 1080), 1920 * 1080 * 2);
        assert!(recommended_mf_output_buf_size(0, 1920, 1080) > 4_000_000);
        assert_eq!(recommended_mf_output_buf_size(0, 3840, 2160), 3840 * 2160 * 2);
        assert_eq!(recommended_mf_output_buf_size(0, 7680, 4320), 16 * 1024 * 1024);
        assert_eq!(recommended_mf_output_buf_size(20 * 1024 * 1024, 1920, 1080), 20 * 1024 * 1024);
    }

    #[test]
    fn mf_encoder_min_qp_only_applies_to_h264_so_h265_cbr_stays_bounded() {
        assert_eq!(mf_encoder_min_qp(VideoCodec::H264), Some(STEADY_MIN_QP));
        assert_eq!(mf_encoder_min_qp(VideoCodec::H265), None);
    }

    #[test]
    fn resolve_standby_prewarm_codec_tracks_last_negotiated_and_h265_availability() {
        assert_eq!(
            resolve_standby_prewarm_codec(
                CodecPreference::Auto,
                VideoCodecPreference::Auto,
                None,
                true
            ),
            VideoCodec::H265
        );
        assert_eq!(
            resolve_standby_prewarm_codec(
                CodecPreference::Auto,
                VideoCodecPreference::Auto,
                Some(VideoCodec::H264),
                true
            ),
            VideoCodec::H264
        );
        assert_eq!(
            resolve_standby_prewarm_codec(
                CodecPreference::Auto,
                VideoCodecPreference::Auto,
                Some(VideoCodec::H265),
                false
            ),
            VideoCodec::H264
        );
        assert_eq!(
            resolve_standby_prewarm_codec(
                CodecPreference::Auto,
                VideoCodecPreference::H264Only,
                Some(VideoCodec::H265),
                true
            ),
            VideoCodec::H264
        );
    }
}
