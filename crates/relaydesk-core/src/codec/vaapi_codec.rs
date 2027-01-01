#![cfg(target_os = "linux")]

use crate::codec::{
    BgraFrame, CodecError, EncodedPacket, EncoderConfig, VideoCodec, VideoDecoder, VideoEncoder,
    bgra_to_nv12_packed, nv12_to_bgra, update_if_changed,
};
use bytes::Bytes;
use kodecs_vaapi::{
    Codec, Color, Display, DrmDeviceIterator,
    decode::{Config as VaDecodeConfig, Decoder as VaDecoder, probe as probe_decode},
    encode::{Config as VaEncodeConfig, Encoder as VaEncoder, probe as probe_encode},
};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::OnceLock;
use tracing::{debug, info};

#[inline]
fn align_even(v: u32) -> u32 {
    v & !1
}

fn to_va_codec(codec: VideoCodec) -> Codec {
    match codec {
        VideoCodec::H264 => Codec::H264,
        VideoCodec::H265 => Codec::H265,
    }
}

fn find_encode_device(codec: VideoCodec) -> Result<PathBuf, CodecError> {
    let va_codec = to_va_codec(codec);
    for path in DrmDeviceIterator::default() {
        let Ok(display) = Display::open_drm_display(&path) else {
            continue;
        };
        if probe_encode(&display, va_codec).is_ok() {
            return Ok(path);
        }
    }
    Err(CodecError::HardwareUnavailable(format!(
        "no Linux VA-API DRM render node with {} hardware encode found",
        codec.label()
    )))
}

fn find_decode_device(codec: VideoCodec) -> bool {
    let va_codec = to_va_codec(codec);
    for path in DrmDeviceIterator::default() {
        let Ok(display) = Display::open_drm_display(&path) else {
            continue;
        };
        if probe_decode(&display, va_codec, None).is_ok() {
            return true;
        }
    }
    false
}

pub(crate) fn supports_hw_h264_encoder() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| find_encode_device(VideoCodec::H264).is_ok())
}

pub(crate) fn supports_hw_h265_encoder() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| find_encode_device(VideoCodec::H265).is_ok())
}

pub(crate) fn supports_hw_h264_decoder() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| find_decode_device(VideoCodec::H264))
}

pub(crate) fn supports_hw_h265_decoder() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| find_decode_device(VideoCodec::H265))
}

/// Hardware H.264 / H.265 encoder backed by Linux VA-API (`kodecs-vaapi`, runtime `dlopen` of `libva.so.2`).
pub struct VaapiVideoEncoder {
    codec: VideoCodec,
    cfg: EncoderConfig,
    device: PathBuf,
    encoder: Option<VaEncoder>,
    enc_width: u32,
    enc_height: u32,
    last_frame: Vec<u8>,
    tight_bgra: Vec<u8>,
    nv12_buf: Vec<u8>,
    nv12_valid: bool,
}

pub type VaapiH264Encoder = VaapiVideoEncoder;

impl VaapiVideoEncoder {
    pub fn new(cfg: EncoderConfig) -> Result<Self, CodecError> {
        Self::new_for(VideoCodec::H264, cfg)
    }

    pub fn new_for(codec: VideoCodec, cfg: EncoderConfig) -> Result<Self, CodecError> {
        let device = find_encode_device(codec)?;
        info!(
            device = %device.display(),
            codec = codec.label(),
            "detected Linux VA-API hardware encoder"
        );
        Ok(Self {
            codec,
            cfg,
            device,
            encoder: None,
            enc_width: 0,
            enc_height: 0,
            last_frame: Vec::new(),
            tight_bgra: Vec::new(),
            nv12_buf: Vec::new(),
            nv12_valid: false,
        })
    }

    fn ensure_encoder(&mut self, width: u32, height: u32) -> Result<(), CodecError> {
        if self.encoder.is_some() && self.enc_width == width && self.enc_height == height {
            return Ok(());
        }

        let fps = (self.cfg.max_fps.round() as u32).clamp(1, 240);
        let bitrate = NonZeroU32::new(self.cfg.bitrate_bps.max(100_000))
            .ok_or_else(|| CodecError::H264("invalid bitrate".into()))?;
        // Reliable TCP/WSS transport handles loss without 2-second IDR spikes; use a long
        // GOP and rely on explicit `force_idr` for connect, display switch, and recovery.
        let gop = NonZeroU32::new((fps * 30).clamp(300, 3600))
            .ok_or_else(|| CodecError::H264("invalid gop".into()))?;

        let va_cfg = VaEncodeConfig {
            codec: to_va_codec(self.codec),
            width,
            height,
            framerate: fps,
            bitrate,
            gop,
            qp: None,
            device: Some(self.device.clone()),
            color: Color::infer(height),
        };

        let encoder = VaEncoder::new(va_cfg).map_err(|e| {
            CodecError::H264(format!(
                "VA-API {} encoder init failed: {e:#}",
                self.codec.label()
            ))
        })?;

        self.last_frame.clear();
        self.nv12_valid = false;
        self.enc_width = width;
        self.enc_height = height;
        self.encoder = Some(encoder);
        Ok(())
    }
}

impl VideoEncoder for VaapiVideoEncoder {
    fn codec(&self) -> VideoCodec {
        self.codec
    }

    fn encode(
        &mut self,
        frame: &BgraFrame,
        force_idr: bool,
    ) -> Result<Option<EncodedPacket>, CodecError> {
        let w = align_even(frame.width);
        let h = align_even(frame.height);
        if w == 0 || h == 0 {
            return Err(CodecError::InvalidDimensions {
                width: frame.width,
                height: frame.height,
            });
        }
        let min_bytes = frame.stride.saturating_mul(h as usize);
        if frame.data.len() < min_bytes || frame.stride < (w as usize) * 4 {
            return Err(CodecError::BufferTooSmall {
                expected: min_bytes,
                actual: frame.data.len(),
            });
        }

        let resolution_changed = self.enc_width != w || self.enc_height != h;
        self.ensure_encoder(w, h)?;

        let row_bytes = (w as usize) * 4;
        let bgra_slice: &[u8] =
            if frame.stride == row_bytes && frame.data.len() == row_bytes * (h as usize) {
                &frame.data
            } else {
                self.tight_bgra.clear();
                self.tight_bgra.reserve(row_bytes * (h as usize));
                for y in 0..(h as usize) {
                    let start = y * frame.stride;
                    self.tight_bgra
                        .extend_from_slice(&frame.data[start..start + row_bytes]);
                }
                &self.tight_bgra
            };

        if self.cfg.skip_identical_frames {
            let changed = update_if_changed(&mut self.last_frame, bgra_slice);
            if !changed && !force_idr && !resolution_changed {
                return Ok(None);
            }
        }

        bgra_to_nv12_packed(bgra_slice, row_bytes, w, h, &mut self.nv12_buf)?;
        self.nv12_valid = true;

        let encoder = self
            .encoder
            .as_mut()
            .ok_or_else(|| CodecError::H264("VA-API encoder missing".into()))?;
        let encoded = encoder
            .encode_nv12(&self.nv12_buf, force_idr || resolution_changed)
            .map_err(|e| CodecError::H264(format!("VA-API encode failed: {e:#}")))?;

        if encoded.data.is_empty() {
            return Ok(None);
        }

        Ok(Some(EncodedPacket {
            codec: self.codec,
            width: w,
            height: h,
            keyframe: encoded.keyframe,
            data: Bytes::from(encoded.data),
        }))
    }

    fn encode_repeat(&mut self, frame: &BgraFrame) -> Result<Option<EncodedPacket>, CodecError> {
        let w = align_even(frame.width);
        let h = align_even(frame.height);
        if self.nv12_valid
            && self.enc_width == w
            && self.enc_height == h
            && let Some(encoder) = self.encoder.as_mut()
        {
            let encoded = encoder
                .encode_nv12(&self.nv12_buf, false)
                .map_err(|e| CodecError::H264(format!("VA-API repeat encode failed: {e:#}")))?;
            if encoded.data.is_empty() {
                return Ok(None);
            }
            return Ok(Some(EncodedPacket {
                codec: self.codec,
                width: w,
                height: h,
                keyframe: encoded.keyframe,
                data: Bytes::from(encoded.data),
            }));
        }
        self.encode(frame, false)
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) {
        self.cfg.bitrate_bps = bitrate_bps;
        if let (Some(enc), Some(nz)) = (
            self.encoder.as_mut(),
            NonZeroU32::new(bitrate_bps.max(100_000)),
        ) {
            enc.set_bitrate(nz);
        }
    }

    fn prewarm(&mut self, width: u32, height: u32) -> Result<(), CodecError> {
        let w = align_even(width);
        let h = align_even(height);
        if w == 0 || h == 0 {
            return Ok(());
        }
        self.ensure_encoder(w, h)
    }

    fn set_skip_identical_frames(&mut self, skip: bool) {
        self.cfg.skip_identical_frames = skip;
    }
}

/// Hardware H.264 / H.265 decoder backed by Linux VA-API (`kodecs-vaapi`, runtime `dlopen` of `libva.so.2`).
pub struct VaapiVideoDecoder {
    decoder: VaDecoder,
    pts: u64,
}

pub type VaapiH264Decoder = VaapiVideoDecoder;

impl VaapiVideoDecoder {
    pub fn new() -> Result<Self, CodecError> {
        Self::new_for(VideoCodec::H264)
    }

    pub fn new_for(codec: VideoCodec) -> Result<Self, CodecError> {
        let cfg = VaDecodeConfig {
            codec: to_va_codec(codec),
            device: None,
        };
        let decoder = VaDecoder::new(cfg).map_err(|e| {
            CodecError::HardwareUnavailable(format!(
                "VA-API {} decoder unavailable: {e:#}",
                codec.label()
            ))
        })?;
        info!(codec = codec.label(), "Linux VA-API hardware decoder initialized");
        Ok(Self { decoder, pts: 0 })
    }
}

impl VideoDecoder for VaapiVideoDecoder {
    fn decode(&mut self, nal_annex_b: &[u8]) -> Result<Option<BgraFrame>, CodecError> {
        self.pts = self.pts.wrapping_add(1);
        let frames = self
            .decoder
            .decode(nal_annex_b, self.pts)
            .map_err(|e| CodecError::H264(format!("VA-API decode failed: {e}")))?;

        let Some(latest) = frames.into_iter().last() else {
            return Ok(None);
        };

        let y_len = (latest.width as usize) * (latest.height as usize);
        if latest.data.len() < y_len + y_len / 2 {
            return Err(CodecError::H264(format!(
                "short VA-API NV12 frame: {} bytes for {}x{}",
                latest.data.len(),
                latest.width,
                latest.height
            )));
        }
        let (y, uv) = latest.data.split_at(y_len);
        let bgra = nv12_to_bgra(y, latest.width, uv, latest.width, latest.width, latest.height)?;
        debug!(w = bgra.width, h = bgra.height, "decoded VA-API frame");
        Ok(Some(bgra))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vaapi_probes_cleanly_and_loopbacks_when_gpu_present() {
        let cfg = EncoderConfig {
            bitrate_bps: 1_500_000,
            max_fps: 30.0,
            skip_identical_frames: false,
            preference: crate::codec::CodecPreference::HardwareOnly,
        };
        let (Ok(mut enc), Ok(mut dec)) = (VaapiH264Encoder::new(cfg), VaapiH264Decoder::new()) else {
            // Expected on headless/WSL2/CI hosts without a VA-API DRM render node.
            return;
        };

        let (w, h) = (640u32, 360u32);
        let mut data = vec![0u8; (w as usize) * (h as usize) * 4];
        let (chunks, _) = data.as_chunks_mut::<4>();
        for px in chunks {
            *px = [200, 60, 30, 255];
        }
        let frame = BgraFrame::from_tight(w, h, data).unwrap();
        let pkt = enc.encode(&frame, true).unwrap().expect("VA-API must emit IDR");
        assert!(pkt.keyframe);
        let decoded = dec.decode(&pkt.data).unwrap().expect("VA-API must decode IDR");
        assert_eq!((decoded.width, decoded.height), (w, h));
    }
}
