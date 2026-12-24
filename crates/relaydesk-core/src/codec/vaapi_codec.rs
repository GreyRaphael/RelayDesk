#![cfg(target_os = "linux")]

use crate::codec::{
    BgraFrame, CodecError, EncodedPacket, EncoderConfig, VideoDecoder, VideoEncoder, bgra_to_nv12,
    nv12_to_bgra, update_if_changed,
};
use bytes::Bytes;
use kodecs_vaapi::{
    Codec, Color, Display, DrmDeviceIterator,
    decode::{Config as VaDecodeConfig, Decoder as VaDecoder},
    encode::{Config as VaEncodeConfig, Encoder as VaEncoder, probe as probe_encode},
};
use std::num::NonZeroU32;
use std::path::PathBuf;
use tracing::{debug, info};

#[inline]
fn align_even(v: u32) -> u32 {
    v & !1
}

fn find_h264_encode_device() -> Result<PathBuf, CodecError> {
    for path in DrmDeviceIterator::default() {
        let Ok(display) = Display::open_drm_display(&path) else {
            continue;
        };
        if probe_encode(&display, Codec::H264).is_ok() {
            return Ok(path);
        }
    }
    Err(CodecError::HardwareUnavailable(
        "no Linux VA-API DRM render node with H.264 hardware encode found".into(),
    ))
}

/// Hardware H.264 encoder backed by Linux VA-API (`kodecs-vaapi`, runtime `dlopen` of `libva.so.2`).
pub struct VaapiH264Encoder {
    cfg: EncoderConfig,
    device: PathBuf,
    encoder: Option<VaEncoder>,
    enc_width: u32,
    enc_height: u32,
    last_frame: Vec<u8>,
    tight_bgra: Vec<u8>,
    y_plane: Vec<u8>,
    uv_plane: Vec<u8>,
    nv12_buf: Vec<u8>,
}

impl VaapiH264Encoder {
    pub fn new(cfg: EncoderConfig) -> Result<Self, CodecError> {
        let device = find_h264_encode_device()?;
        info!(device = %device.display(), "detected Linux VA-API H.264 hardware encoder");
        Ok(Self {
            cfg,
            device,
            encoder: None,
            enc_width: 0,
            enc_height: 0,
            last_frame: Vec::new(),
            tight_bgra: Vec::new(),
            y_plane: Vec::new(),
            uv_plane: Vec::new(),
            nv12_buf: Vec::new(),
        })
    }

    fn ensure_encoder(&mut self, width: u32, height: u32) -> Result<(), CodecError> {
        if self.encoder.is_some() && self.enc_width == width && self.enc_height == height {
            return Ok(());
        }

        let fps = (self.cfg.max_fps.round() as u32).clamp(1, 240);
        let bitrate = NonZeroU32::new(self.cfg.bitrate_bps.max(100_000))
            .ok_or_else(|| CodecError::H264("invalid bitrate".into()))?;
        let gop = NonZeroU32::new((fps * 2).max(30))
            .ok_or_else(|| CodecError::H264("invalid gop".into()))?;

        let va_cfg = VaEncodeConfig {
            codec: Codec::H264,
            width,
            height,
            framerate: fps,
            bitrate,
            gop,
            qp: None,
            device: Some(self.device.clone()),
            color: Color::infer(height),
        };

        let encoder = VaEncoder::new(va_cfg)
            .map_err(|e| CodecError::H264(format!("VA-API H.264 encoder init failed: {e:#}")))?;

        self.last_frame.clear();
        self.enc_width = width;
        self.enc_height = height;
        self.encoder = Some(encoder);
        Ok(())
    }
}

impl VideoEncoder for VaapiH264Encoder {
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

        let changed = update_if_changed(&mut self.last_frame, bgra_slice);
        if self.cfg.skip_identical_frames && !changed && !force_idr && !resolution_changed {
            return Ok(None);
        }

        bgra_to_nv12(
            bgra_slice,
            row_bytes,
            w,
            h,
            &mut self.y_plane,
            &mut self.uv_plane,
        )?;
        self.nv12_buf.clear();
        self.nv12_buf.reserve(self.y_plane.len() + self.uv_plane.len());
        self.nv12_buf.extend_from_slice(&self.y_plane);
        self.nv12_buf.extend_from_slice(&self.uv_plane);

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
            width: w,
            height: h,
            keyframe: encoded.keyframe,
            data: Bytes::from(encoded.data),
        }))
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
}

/// Hardware H.264 decoder backed by Linux VA-API (`kodecs-vaapi`, runtime `dlopen` of `libva.so.2`).
pub struct VaapiH264Decoder {
    decoder: VaDecoder,
    pts: u64,
}

impl VaapiH264Decoder {
    pub fn new() -> Result<Self, CodecError> {
        let decoder = VaDecoder::new(VaDecodeConfig::new())
            .map_err(|e| CodecError::HardwareUnavailable(format!("VA-API H.264 decoder unavailable: {e:#}")))?;
        Ok(Self { decoder, pts: 0 })
    }
}

impl VideoDecoder for VaapiH264Decoder {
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
        for px in data.chunks_exact_mut(4) {
            px[0] = 200;
            px[1] = 60;
            px[2] = 30;
            px[3] = 255;
        }
        let frame = BgraFrame::from_tight(w, h, data).unwrap();
        let pkt = enc.encode(&frame, true).unwrap().expect("VA-API must emit IDR");
        assert!(pkt.keyframe);
        let decoded = dec.decode(&pkt.data).unwrap().expect("VA-API must decode IDR");
        assert_eq!((decoded.width, decoded.height), (w, h));
    }
}
