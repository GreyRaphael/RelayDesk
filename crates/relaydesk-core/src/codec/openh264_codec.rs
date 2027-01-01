use crate::codec::{
    BgraFrame, CodecError, EncodedPacket, EncoderConfig, VideoEncoder, align_even,
    update_if_changed,
};
#[cfg(any(not(target_os = "windows"), test))]
use crate::codec::VideoDecoder;
use bytes::Bytes;
#[cfg(any(not(target_os = "windows"), test))]
use openh264::decoder::Decoder;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig as Oh264Config, FrameRate, FrameType,
    RateControlMode, UsageType,
};
use openh264::formats::YUVSource;
use std::time::{Duration, Instant};
use yuvutils_rs::{YuvConversionMode, YuvPlanarImageMut, YuvRange, YuvStandardMatrix, bgra_to_yuv420};
#[cfg(any(not(target_os = "windows"), test))]
use yuvutils_rs::{YuvPlanarImage, yuv420_to_bgra};

/// Minimum interval between software OpenH264 encoder re-initializations on ABR bitrate tweaks
/// so small adaptive adjustments do not trigger disruptive IDR spikes.
const OPENH264_REINIT_COOLDOWN: Duration = Duration::from_secs(4);

/// Zero-copy borrowed view over reusable Y/U/V planes for OpenH264 encoding.
struct PlanarYuvRef<'a> {
    width: usize,
    height: usize,
    y: &'a [u8],
    u: &'a [u8],
    v: &'a [u8],
}

impl YUVSource for PlanarYuvRef<'_> {
    fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    fn strides(&self) -> (usize, usize, usize) {
        (self.width, self.width / 2, self.width / 2)
    }

    fn y(&self) -> &[u8] {
        self.y
    }

    fn u(&self) -> &[u8] {
        self.u
    }

    fn v(&self) -> &[u8] {
        self.v
    }
}

/// Low-latency software H.264 encoder backed by Cisco OpenH264 + SIMD `yuvutils-rs`.
pub struct OpenH264Encoder {
    cfg: EncoderConfig,
    applied_bitrate_bps: u32,
    last_reinit_at: Option<Instant>,
    encoder: Option<Encoder>,
    enc_width: u32,
    enc_height: u32,
    last_frame: Vec<u8>,
    /// Tightly-packed BGRA scratch buffer when capture stride differs or odd dims are cropped.
    tight_bgra: Vec<u8>,
    y_plane: Vec<u8>,
    u_plane: Vec<u8>,
    v_plane: Vec<u8>,
    yuv_valid: bool,
}

impl OpenH264Encoder {
    pub fn new(cfg: EncoderConfig) -> Self {
        Self {
            applied_bitrate_bps: cfg.bitrate_bps,
            last_reinit_at: Instant::now().checked_sub(OPENH264_REINIT_COOLDOWN),
            cfg,
            encoder: None,
            enc_width: 0,
            enc_height: 0,
            last_frame: Vec::new(),
            tight_bgra: Vec::new(),
            y_plane: Vec::new(),
            u_plane: Vec::new(),
            v_plane: Vec::new(),
            yuv_valid: false,
        }
    }

    fn encode_current_yuv(
        &mut self,
        w: u32,
        h: u32,
        force_idr: bool,
    ) -> Result<Option<EncodedPacket>, CodecError> {
        let yuv = PlanarYuvRef {
            width: w as usize,
            height: h as usize,
            y: &self.y_plane,
            u: &self.u_plane,
            v: &self.v_plane,
        };

        let encoder = self
            .encoder
            .as_mut()
            .ok_or_else(|| CodecError::H264("encoder missing".into()))?;
        if force_idr {
            encoder.force_intra_frame();
        }

        let bitstream = encoder
            .encode(&yuv)
            .map_err(|e| CodecError::H264(format!("encode failed: {e}")))?;

        let frame_type = bitstream.frame_type();
        if matches!(frame_type, FrameType::Skip | FrameType::Invalid) {
            return Ok(None);
        }

        let keyframe = matches!(frame_type, FrameType::IDR | FrameType::I);
        let data = Bytes::from(bitstream.to_vec());
        if data.is_empty() {
            return Ok(None);
        }

        Ok(Some(EncodedPacket {
            codec: crate::codec::VideoCodec::H264,
            width: w,
            height: h,
            keyframe,
            data,
        }))
    }

    fn ensure_encoder(&mut self, width: u32, height: u32) -> Result<(), CodecError> {
        if self.encoder.is_some() && self.enc_width == width && self.enc_height == height {
            return Ok(());
        }

        let oh_cfg = Oh264Config::new()
            .bitrate(BitRate::from_bps(self.cfg.bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(self.cfg.max_fps))
            .rate_control_mode(RateControlMode::Bitrate)
            .usage_type(UsageType::ScreenContentRealTime)
            .complexity(Complexity::Low)
            .skip_frames(true)
            .debug(false);

        let api = openh264::OpenH264API::from_source();
        let encoder = Encoder::with_api_config(api, oh_cfg)
            .map_err(|e| CodecError::H264(format!("init encoder failed: {e}")))?;

        let y_len = (width as usize) * (height as usize);
        let uv_len = ((width as usize) / 2) * ((height as usize) / 2);
        self.y_plane.resize(y_len, 0);
        self.u_plane.resize(uv_len, 128);
        self.v_plane.resize(uv_len, 128);
        self.last_frame.clear();
        self.yuv_valid = false;
        self.enc_width = width;
        self.enc_height = height;
        self.applied_bitrate_bps = self.cfg.bitrate_bps;
        self.last_reinit_at = Some(Instant::now());
        self.encoder = Some(encoder);
        Ok(())
    }
}

impl VideoEncoder for OpenH264Encoder {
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
        // Apply pending software bitrate change only when delta is substantial (>=15%)
        // and cooldown has elapsed, preventing ABR stutter storms.
        let bitrate_delta = self.cfg.bitrate_bps.abs_diff(self.applied_bitrate_bps);
        let threshold = (self.applied_bitrate_bps / 7).max(200_000);
        if self.encoder.is_some()
            && bitrate_delta >= threshold
            && self
                .last_reinit_at
                .is_none_or(|t| t.elapsed() >= OPENH264_REINIT_COOLDOWN)
        {
            self.encoder = None;
        }
        self.ensure_encoder(w, h)?;

        let row_bytes = (w as usize) * 4;
        let bgra_slice: &[u8] = if frame.stride == row_bytes && frame.data.len() == row_bytes * (h as usize) {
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

        let mut planar = YuvPlanarImageMut {
            y_plane: yuvutils_rs::BufferStoreMut::Borrowed(&mut self.y_plane),
            y_stride: w,
            u_plane: yuvutils_rs::BufferStoreMut::Borrowed(&mut self.u_plane),
            u_stride: w / 2,
            v_plane: yuvutils_rs::BufferStoreMut::Borrowed(&mut self.v_plane),
            v_stride: w / 2,
            width: w,
            height: h,
        };

        bgra_to_yuv420(
            &mut planar,
            bgra_slice,
            row_bytes as u32,
            YuvRange::Limited,
            YuvStandardMatrix::Bt601,
            YuvConversionMode::Fast,
        )
        .map_err(|e| CodecError::YuvConversion(format!("{e:?}")))?;
        self.yuv_valid = true;

        self.encode_current_yuv(w, h, force_idr || resolution_changed)
    }

    fn encode_repeat(&mut self, frame: &BgraFrame) -> Result<Option<EncodedPacket>, CodecError> {
        let w = align_even(frame.width);
        let h = align_even(frame.height);
        if self.encoder.is_some() && self.yuv_valid && self.enc_width == w && self.enc_height == h {
            return self.encode_current_yuv(w, h, false);
        }
        self.encode(frame, false)
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) {
        self.cfg.bitrate_bps = bitrate_bps;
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

/// Software H.264 decoder backed by Cisco OpenH264 + SIMD `yuvutils-rs`.
#[cfg(any(not(target_os = "windows"), test))]
pub struct OpenH264Decoder {
    decoder: Decoder,
}

#[cfg(any(not(target_os = "windows"), test))]
impl OpenH264Decoder {
    pub fn new() -> Result<Self, CodecError> {
        let decoder = Decoder::new()
            .map_err(|e| CodecError::H264(format!("init decoder failed: {e}")))?;
        Ok(Self { decoder })
    }
}

#[cfg(any(not(target_os = "windows"), test))]
impl VideoDecoder for OpenH264Decoder {
    fn decode(&mut self, nal_annex_b: &[u8]) -> Result<Option<BgraFrame>, CodecError> {
        let Some(yuv) = self
            .decoder
            .decode(nal_annex_b)
            .map_err(|e| CodecError::H264(format!("decode failed: {e}")))?
        else {
            return Ok(None);
        };

        let (w, h) = yuv.dimensions();
        let (y_stride, u_stride, v_stride) = yuv.strides();
        let planar = YuvPlanarImage {
            y_plane: yuv.y(),
            y_stride: y_stride as u32,
            u_plane: yuv.u(),
            u_stride: u_stride as u32,
            v_plane: yuv.v(),
            v_stride: v_stride as u32,
            width: w as u32,
            height: h as u32,
        };

        let bgra_stride = w * 4;
        let mut bgra = vec![0u8; bgra_stride * h];
        yuv420_to_bgra(
            &planar,
            &mut bgra,
            bgra_stride as u32,
            YuvRange::Limited,
            YuvStandardMatrix::Bt601,
        )
        .map_err(|e| CodecError::YuvConversion(format!("{e:?}")))?;

        Ok(Some(BgraFrame {
            width: w as u32,
            height: h as u32,
            stride: bgra_stride,
            data: bgra,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn make_test_frame(w: u32, h: u32, bar_offset: u32) -> BgraFrame {
        let stride = (w as usize) * 4;
        let mut data = vec![0u8; stride * (h as usize)];
        for y in 0..h {
            for x in 0..w {
                let idx = (y as usize) * stride + (x as usize) * 4;
                let in_bar = ((x + bar_offset) % 160) < 40;
                // Distinct high-contrast color regions (B, G, R, A)
                if in_bar {
                    data[idx] = 220; // B
                    data[idx + 1] = 40; // G
                    data[idx + 2] = 30; // R
                    data[idx + 3] = 255;
                } else if y < h / 2 {
                    data[idx] = 40;
                    data[idx + 1] = 200;
                    data[idx + 2] = 40;
                    data[idx + 3] = 255;
                } else {
                    data[idx] = 30;
                    data[idx + 1] = 40;
                    data[idx + 2] = 220;
                    data[idx + 3] = 255;
                }
            }
        }
        BgraFrame {
            width: w,
            height: h,
            stride,
            data,
        }
    }

    #[test]
    fn encode_decode_1080p_loopback_and_static_skip() {
        let mut enc = OpenH264Encoder::new(EncoderConfig::default());
        let mut dec = OpenH264Decoder::new().unwrap();

        let f1 = make_test_frame(1920, 1080, 0);
        let t0 = Instant::now();
        let pkt1 = enc.encode(&f1, false).unwrap().expect("first frame must encode");
        assert!(pkt1.keyframe);
        assert_eq!((pkt1.width, pkt1.height), (1920, 1080));

        let decoded1 = dec.decode(&pkt1.data).unwrap().expect("must decode IDR");
        assert_eq!((decoded1.width, decoded1.height), (1920, 1080));
        let elapsed = t0.elapsed();
        eprintln!(
            "1080p IDR encode+decode roundtrip: {:?}, compressed size: {} bytes",
            elapsed,
            pkt1.data.len()
        );

        // Identical frame must be skipped when force_idr == false
        assert!(enc.encode(&f1, false).unwrap().is_none());

        // Forced IDR must emit a keyframe even for identical pixels
        let pkt_idr = enc.encode(&f1, true).unwrap().expect("force_idr must encode");
        assert!(pkt_idr.keyframe);
        let decoded_idr = dec.decode(&pkt_idr.data).unwrap().expect("must decode forced IDR");
        assert_eq!((decoded_idr.width, decoded_idr.height), (1920, 1080));

        // Repeat encode reuses cached YUV planes and produces a valid decodable frame (or Skip)
        if let Some(rp) = enc.encode_repeat(&f1).unwrap() {
            assert_eq!((rp.width, rp.height), (1920, 1080));
            let decoded_rp = dec.decode(&rp.data).unwrap().expect("must decode repeat frame");
            assert_eq!((decoded_rp.width, decoded_rp.height), (1920, 1080));
        }

        // Moving frame should produce a smaller P-frame and decode cleanly
        let f2 = make_test_frame(1920, 1080, 16);
        let pkt2 = enc.encode(&f2, false).unwrap().expect("changed frame must encode");
        let decoded2 = dec.decode(&pkt2.data).unwrap().expect("must decode P-frame");
        assert_eq!((decoded2.width, decoded2.height), (1920, 1080));

        // Sanity-check bottom-right red-dominant pixel (x=100, y=900 is outside bar for offset 16)
        let px = (900 * decoded2.stride) + (100 * 4);
        assert!(
            decoded2.data[px + 2] > 150 && decoded2.data[px] < 100,
            "expected red pixel, got BGRA=({},{},{},{})",
            decoded2.data[px],
            decoded2.data[px + 1],
            decoded2.data[px + 2],
            decoded2.data[px + 3]
        );
    }

    #[test]
    fn dynamic_resolution_change_reinitializes_cleanly() {
        let mut enc = OpenH264Encoder::new(EncoderConfig::default());
        let mut dec = OpenH264Decoder::new().unwrap();

        let small = make_test_frame(640, 360, 0);
        let p1 = enc.encode(&small, false).unwrap().unwrap();
        let d1 = dec.decode(&p1.data).unwrap().unwrap();
        assert_eq!((d1.width, d1.height), (640, 360));

        let large = make_test_frame(1280, 720, 8);
        let p2 = enc.encode(&large, false).unwrap().unwrap();
        assert!(p2.keyframe, "resolution change must emit IDR");
        let d2 = dec.decode(&p2.data).unwrap().unwrap();
        assert_eq!((d2.width, d2.height), (1280, 720));
    }
}
