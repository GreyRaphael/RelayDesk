//! Android `MediaCodec` (`libmediandk.so`) hardware H.264 decoder with Annex-B SPS/PPS
//! extraction, dynamic reconfiguration on resolution change, inclusive crop handling, and
//! NV12 / I420 planar conversion to tightly packed BGRA.
//!
//! Pure Annex-B, SPS, and YUV plane-unpack helpers are compiled under `test` on all platforms
//! so they stay unit-tested in Linux/Windows CI without requiring an Android NDK locally.

use super::{BgraFrame, CodecError};
use yuvutils_rs::{
    YuvBiPlanarImage, YuvConversionMode, YuvPlanarImage, YuvRange, YuvStandardMatrix,
    yuv_nv12_to_bgra, yuv420_to_bgra,
};

const COLOR_FORMAT_YUV420_PLANAR: i32 = 19; // I420
const COLOR_FORMAT_YUV420_SEMI_PLANAR: i32 = 21; // NV12
const COLOR_FORMAT_YUV420_PACKED_SEMI_PLANAR: i32 = 39; // NV12
const QOMX_COLOR_FORMAT_YUV420_PACKED_SEMI_PLANAR_32M: i32 = 0x7FA3_0C04; // Qualcomm linear NV12

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AnnexBPacketInfo {
    pub(crate) sps: Option<Vec<u8>>,
    pub(crate) pps: Option<Vec<u8>>,
    pub(crate) has_idr: bool,
    pub(crate) has_slice: bool,
}

/// Split an H.264 Annex-B buffer into raw NAL payloads (without start codes).
fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts: Vec<(usize, usize)> = Vec::new(); // (start_of_code, start_of_nal)
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            }
        }
        i += 1;
    }

    let mut out = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let (_, payload_start) = starts[idx];
        let payload_end = starts
            .get(idx + 1)
            .map(|(next_code, _)| *next_code)
            .unwrap_or(data.len());
        if payload_start < payload_end {
            out.push(&data[payload_start..payload_end]);
        }
    }
    out
}

fn with_start_code(nal_payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + nal_payload.len());
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(nal_payload);
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HevcAnnexBPacketInfo {
    pub(crate) vps: Option<Vec<u8>>,
    pub(crate) sps: Option<Vec<u8>>,
    pub(crate) pps: Option<Vec<u8>>,
    pub(crate) has_idr: bool,
    pub(crate) has_slice: bool,
}

/// Extract HEVC (H.265) VPS/SPS/PPS (normalized with 4-byte Annex-B start codes) and slice flags.
pub(crate) fn extract_hevc_annex_b_info(data: &[u8]) -> HevcAnnexBPacketInfo {
    let mut info = HevcAnnexBPacketInfo {
        vps: None,
        sps: None,
        pps: None,
        has_idr: false,
        has_slice: false,
    };
    for nal in split_annex_b_nals(data) {
        if nal.len() < 2 {
            continue;
        }
        // HEVC NAL header is 2 bytes: `[forbidden(1)][nal_unit_type(6)][nuh_layer_id(6)][tid(3)]`.
        let nal_type = (nal[0] >> 1) & 0x3F;
        match nal_type {
            // Trailing/leading/RASL/RADL non-IDR VCL slices
            0..=9 | 16..=18 => info.has_slice = true,
            // IDR_W_RADL (19), IDR_N_LP (20), CRA_NUT (21)
            19..=21 => {
                info.has_idr = true;
                info.has_slice = true;
            }
            32 => info.vps = Some(with_start_code(nal)),
            33 => info.sps = Some(with_start_code(nal)),
            34 => info.pps = Some(with_start_code(nal)),
            _ => {}
        }
    }
    info
}

/// Android `AMediaCodec` (`video/hevc`) expects VPS + SPS + PPS concatenated into a single `csd-0`.
pub(crate) fn build_hevc_csd0(vps: &[u8], sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vps.len() + sps.len() + pps.len());
    out.extend_from_slice(vps);
    out.extend_from_slice(sps);
    out.extend_from_slice(pps);
    out
}

/// Extract SPS/PPS (normalized with 4-byte Annex-B start codes) and slice flags.
pub(crate) fn extract_annex_b_info(data: &[u8]) -> AnnexBPacketInfo {
    let mut info = AnnexBPacketInfo {
        sps: None,
        pps: None,
        has_idr: false,
        has_slice: false,
    };
    for nal in split_annex_b_nals(data) {
        let Some(&hdr) = nal.first() else {
            continue;
        };
        match hdr & 0x1F {
            1..=4 => info.has_slice = true,
            5 => {
                info.has_idr = true;
                info.has_slice = true;
            }
            7 => info.sps = Some(with_start_code(nal)),
            8 => info.pps = Some(with_start_code(nal)),
            _ => {}
        }
    }
    info
}

fn remove_emulation_prevention(rbsp_src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp_src.len());
    let mut zeros = 0u8;
    for &b in rbsp_src {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        out.push(b);
        if b == 0 {
            zeros = zeros.saturating_add(1);
        } else {
            zeros = 0;
        }
    }
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte_idx = self.bit_pos / 8;
        let bit_idx = 7 - (self.bit_pos % 8);
        let byte = *self.data.get(byte_idx)?;
        self.bit_pos += 1;
        Some(((byte >> bit_idx) & 1) as u32)
    }

    fn read_bits(&mut self, count: u32) -> Option<u32> {
        let mut val = 0u32;
        for _ in 0..count {
            val = (val << 1) | self.read_bit()?;
        }
        Some(val)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0u32;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        Some(((1u32 << leading_zeros) - 1) + suffix)
    }

    fn read_se(&mut self) -> Option<i32> {
        let v = self.read_ue()?;
        let mag = v.div_ceil(2) as i32;
        Some(if v % 2 == 1 { mag } else { -mag })
    }

    fn skip_scaling_list(&mut self, size: usize) -> Option<()> {
        let mut last_scale = 8i32;
        let mut next_scale = 8i32;
        for _ in 0..size {
            if next_scale != 0 {
                let delta = self.read_se()?;
                if !(-128..=127).contains(&delta) {
                    return None;
                }
                next_scale = (last_scale + delta).rem_euclid(256);
            }
            if next_scale != 0 {
                last_scale = next_scale;
            }
        }
        Some(())
    }
}

/// Parse display `(width, height)` from an H.264 SPS NAL (with or without Annex-B start code).
pub(crate) fn parse_sps_dimensions(sps_nal: &[u8]) -> Option<(u32, u32)> {
    let payload = if sps_nal.starts_with(&[0, 0, 0, 1]) {
        &sps_nal[4..]
    } else if sps_nal.starts_with(&[0, 0, 1]) {
        &sps_nal[3..]
    } else {
        sps_nal
    };
    if payload.len() < 4 || (payload[0] & 0x1F) != 7 {
        return None;
    }
    let rbsp = remove_emulation_prevention(&payload[1..]);
    let mut br = BitReader::new(&rbsp);

    let profile_idc = br.read_bits(8)?;
    let _constraints = br.read_bits(8)?;
    let _level_idc = br.read_bits(8)?;
    let _sps_id = br.read_ue()?;

    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane_flag = 0u32;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = br.read_ue()?;
        if chroma_format_idc == 3 {
            separate_colour_plane_flag = br.read_bit()?;
        }
        let _bit_depth_luma = br.read_ue()?;
        let _bit_depth_chroma = br.read_ue()?;
        let _qpprime_y_zero = br.read_bit()?;
        if br.read_bit()? == 1 {
            let list_count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..list_count {
                if br.read_bit()? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    br.skip_scaling_list(size)?;
                }
            }
        }
    }

    let _log2_max_frame_num = br.read_ue()?;
    let pic_order_cnt_type = br.read_ue()?;
    if pic_order_cnt_type == 0 {
        let _log2_max_poc = br.read_ue()?;
    } else if pic_order_cnt_type == 1 {
        let _delta_pic_order = br.read_bit()?;
        let _offset_for_non_ref = br.read_se()?;
        let _offset_for_top_to_bottom = br.read_se()?;
        let num_ref = br.read_ue()?;
        for _ in 0..num_ref {
            let _ = br.read_se()?;
        }
    }

    let _max_num_ref_frames = br.read_ue()?;
    let _gaps_in_frame_num = br.read_bit()?;
    let pic_width_in_mbs_minus1 = br.read_ue()?;
    let pic_height_in_map_units_minus1 = br.read_ue()?;
    let frame_mbs_only_flag = br.read_bit()?;
    if frame_mbs_only_flag == 0 {
        let _mb_adaptive = br.read_bit()?;
    }
    let _direct_8x8 = br.read_bit()?;

    let raw_w = (pic_width_in_mbs_minus1 + 1).checked_mul(16)?;
    let raw_h = (pic_height_in_map_units_minus1 + 1)
        .checked_mul(2 - frame_mbs_only_flag)?
        .checked_mul(16)?;

    let (crop_l, crop_r, crop_t, crop_b) = if br.read_bit()? == 1 {
        (br.read_ue()?, br.read_ue()?, br.read_ue()?, br.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };

    let chroma_array_type = if separate_colour_plane_flag == 1 {
        0
    } else {
        chroma_format_idc
    };
    let (crop_unit_x, crop_unit_y) = match chroma_array_type {
        0 => (1u32, 2 - frame_mbs_only_flag),
        1 => (2, 2 * (2 - frame_mbs_only_flag)),
        2 => (2, 2 - frame_mbs_only_flag),
        3 => (1, 2 - frame_mbs_only_flag),
        _ => return None,
    };

    let w = raw_w.checked_sub(crop_l.checked_add(crop_r)?.checked_mul(crop_unit_x)?)?;
    let h = raw_h.checked_sub(crop_t.checked_add(crop_b)?.checked_mul(crop_unit_y)?)?;
    (w > 0 && h > 0 && w <= 8192 && h <= 8192).then_some((w, h))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OutputFormatInfo {
    pub(crate) color_format: i32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) stride: u32,
    pub(crate) slice_height: u32,
    /// Optional inclusive crop rectangle `(left, top, right, bottom)` from `AMediaFormat`.
    pub(crate) crop: Option<(u32, u32, u32, u32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResolvedFrameRect {
    pub(crate) x: usize,
    pub(crate) y: usize,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) stride: usize,
    pub(crate) slice_height: usize,
}

/// Resolve aligned visible geometry from Android `AMediaFormat` output metadata.
pub(crate) fn resolve_output_geometry(fmt: &OutputFormatInfo) -> Result<ResolvedFrameRect, CodecError> {
    if fmt.width == 0 || fmt.height == 0 {
        return Err(CodecError::InvalidDimensions {
            width: fmt.width,
            height: fmt.height,
        });
    }
    let stride = fmt.stride.max(fmt.width) as usize;
    let slice_height = fmt.slice_height.max(fmt.height) as usize;

    let (vx, vy, vw, vh) = if let Some((l, t, r, b)) = fmt.crop
        && r >= l
        && b >= t
        && (r as usize) < stride
        && (b as usize) < slice_height
    {
        (l, t, r - l + 1, b - t + 1)
    } else {
        (0, 0, fmt.width, fmt.height)
    };

    // Align origin and dimensions to even pixels for 4:2:0 chroma subsampling.
    let x = (vx & !1) as usize;
    let y = (vy & !1) as usize;
    let width = vw & !1;
    let height = vh & !1;
    if width == 0 || height == 0 {
        return Err(CodecError::InvalidDimensions { width, height });
    }
    Ok(ResolvedFrameRect {
        x,
        y,
        width,
        height,
        stride,
        slice_height,
    })
}

fn slice_strided_plane<'a>(
    buf: &'a [u8],
    offset: usize,
    stride: usize,
    row_width: usize,
    rows: usize,
    label: &str,
) -> Result<(std::borrow::Cow<'a, [u8]>, u32), CodecError> {
    if rows == 0 || row_width == 0 {
        return Err(CodecError::H264(format!("empty MediaCodec {label} plane")));
    }
    // `yuvutils-rs 0.8.3` rejects strided slices where `stride != row_width` (upstream bug in
    // `yuv_error.rs`), so borrow zero-copy only when already tightly packed; otherwise repack
    // visible pixels tightly into `row_width * rows`.
    if stride == row_width {
        let full_len = stride
            .checked_mul(rows)
            .ok_or_else(|| CodecError::H264(format!("MediaCodec {label} plane size overflow")))?;
        if let Some(full_end) = offset.checked_add(full_len)
            && let Some(slice) = buf.get(offset..full_end)
        {
            return Ok((std::borrow::Cow::Borrowed(slice), stride as u32));
        }
    }
    let min_span = (rows - 1)
        .checked_mul(stride)
        .and_then(|v| v.checked_add(row_width))
        .and_then(|v| offset.checked_add(v))
        .ok_or_else(|| CodecError::H264(format!("MediaCodec {label} span overflow")))?;
    if min_span > buf.len() {
        return Err(CodecError::H264(format!(
            "short MediaCodec {label} buffer: len={}, need={min_span}",
            buf.len()
        )));
    }
    let mut packed = Vec::with_capacity(row_width * rows);
    for r in 0..rows {
        let start = offset + r * stride;
        packed.extend_from_slice(&buf[start..start + row_width]);
    }
    Ok((std::borrow::Cow::Owned(packed), row_width as u32))
}

/// Convert an Android `MediaCodec` ByteBuffer YUV output frame (I420 or NV12) into tightly
/// packed BGRA, respecting `stride`, `slice-height`, and inclusive `crop-*` metadata.
pub(crate) fn unpack_mediacodec_yuv_to_bgra(
    buf: &[u8],
    fmt: &OutputFormatInfo,
) -> Result<BgraFrame, CodecError> {
    let rect = resolve_output_geometry(fmt)?;
    let y_plane_bytes = rect
        .stride
        .checked_mul(rect.slice_height)
        .ok_or_else(|| CodecError::H264("MediaCodec Y plane size overflow".into()))?;
    let y_off = rect
        .y
        .checked_mul(rect.stride)
        .and_then(|v| v.checked_add(rect.x))
        .ok_or_else(|| CodecError::H264("MediaCodec Y offset overflow".into()))?;
    let (y_plane, y_stride) = slice_strided_plane(
        buf,
        y_off,
        rect.stride,
        rect.width as usize,
        rect.height as usize,
        "Y",
    )?;

    let bgra_stride = (rect.width as usize)
        .checked_mul(4)
        .ok_or_else(|| CodecError::H264("MediaCodec BGRA stride overflow".into()))?;
    let bgra_bytes = bgra_stride
        .checked_mul(rect.height as usize)
        .ok_or_else(|| CodecError::H264("MediaCodec BGRA buffer overflow".into()))?;
    let mut bgra = vec![0u8; bgra_bytes];
    let chroma_h = (rect.height as usize) / 2;

    match fmt.color_format {
        COLOR_FORMAT_YUV420_SEMI_PLANAR
        | COLOR_FORMAT_YUV420_PACKED_SEMI_PLANAR
        | QOMX_COLOR_FORMAT_YUV420_PACKED_SEMI_PLANAR_32M => {
            let uv_row_off = (rect.y / 2)
                .checked_mul(rect.stride)
                .and_then(|v| v.checked_add(rect.x))
                .ok_or_else(|| CodecError::H264("MediaCodec UV offset overflow".into()))?;
            let uv_off = y_plane_bytes
                .checked_add(uv_row_off)
                .ok_or_else(|| CodecError::H264("MediaCodec UV offset overflow".into()))?;
            let (uv_plane, uv_stride) = slice_strided_plane(
                buf,
                uv_off,
                rect.stride,
                rect.width as usize,
                chroma_h,
                "NV12 UV",
            )?;
            let bi_planar = YuvBiPlanarImage {
                y_plane: y_plane.as_ref(),
                y_stride,
                uv_plane: uv_plane.as_ref(),
                uv_stride,
                width: rect.width,
                height: rect.height,
            };
            yuv_nv12_to_bgra(
                &bi_planar,
                &mut bgra,
                bgra_stride as u32,
                YuvRange::Limited,
                YuvStandardMatrix::Bt601,
                YuvConversionMode::Fast,
            )
            .map_err(|e| CodecError::YuvConversion(format!("{e:?}")))?;
        }
        COLOR_FORMAT_YUV420_PLANAR => {
            let c_stride = rect.stride.div_ceil(2);
            let c_slice_h = rect.slice_height.div_ceil(2);
            let c_plane_bytes = c_stride
                .checked_mul(c_slice_h)
                .ok_or_else(|| CodecError::H264("MediaCodec chroma plane overflow".into()))?;
            let c_w = (rect.width as usize) / 2;
            let c_crop_off = (rect.y / 2)
                .checked_mul(c_stride)
                .and_then(|v| v.checked_add(rect.x / 2))
                .ok_or_else(|| CodecError::H264("MediaCodec chroma crop overflow".into()))?;

            let u_off = y_plane_bytes.checked_add(c_crop_off).ok_or_else(|| {
                CodecError::H264("MediaCodec U offset overflow".into())
            })?;
            let v_off = y_plane_bytes
                .checked_add(c_plane_bytes)
                .and_then(|v| v.checked_add(c_crop_off))
                .ok_or_else(|| CodecError::H264("MediaCodec V offset overflow".into()))?;

            let (u_plane, u_stride) =
                slice_strided_plane(buf, u_off, c_stride, c_w, chroma_h, "I420 U")?;
            let (v_plane, v_stride) =
                slice_strided_plane(buf, v_off, c_stride, c_w, chroma_h, "I420 V")?;
            let planar = YuvPlanarImage {
                y_plane: y_plane.as_ref(),
                y_stride,
                u_plane: u_plane.as_ref(),
                u_stride,
                v_plane: v_plane.as_ref(),
                v_stride,
                width: rect.width,
                height: rect.height,
            };
            yuv420_to_bgra(
                &planar,
                &mut bgra,
                bgra_stride as u32,
                YuvRange::Limited,
                YuvStandardMatrix::Bt601,
            )
            .map_err(|e| CodecError::YuvConversion(format!("{e:?}")))?;
        }
        other => {
            return Err(CodecError::H264(format!(
                "unsupported MediaCodec output color format: 0x{other:x} ({other})"
            )));
        }
    }

    Ok(BgraFrame {
        width: rect.width,
        height: rect.height,
        stride: bgra_stride,
        data: bgra,
    })
}

#[cfg(target_os = "android")]
mod imp {
    use super::*;
    use crate::codec::{VideoCodec, VideoDecoder};
    use ndk_sys::{
        AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG, AMEDIACODEC_BUFFER_FLAG_KEY_FRAME,
        AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED, AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED,
        AMEDIACODEC_INFO_TRY_AGAIN_LATER, AMediaCodec, AMediaCodec_configure,
        AMediaCodec_createDecoderByType, AMediaCodec_delete, AMediaCodec_dequeueInputBuffer,
        AMediaCodec_dequeueOutputBuffer, AMediaCodec_getInputBuffer, AMediaCodec_getOutputBuffer,
        AMediaCodec_getOutputFormat, AMediaCodec_queueInputBuffer,
        AMediaCodec_releaseOutputBuffer, AMediaCodec_start, AMediaCodec_stop,
        AMediaCodecBufferInfo, AMediaFormat, AMediaFormat_delete, AMediaFormat_getInt32,
        AMediaFormat_new, AMediaFormat_setBuffer, AMediaFormat_setInt32, AMediaFormat_setString,
        media_status_t,
    };
    use std::ffi::CStr;
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};
    use tracing::{debug, info};

    const FIRST_OUTPUT_TIMEOUT_US: i64 = 150_000;
    const STEADY_OUTPUT_TIMEOUT_US: i64 = 15_000;
    const INPUT_TIMEOUT_US: i64 = 20_000;

    fn mime_for(codec: VideoCodec) -> &'static CStr {
        match codec {
            VideoCodec::H264 => c"video/avc",
            VideoCodec::H265 => c"video/hevc",
        }
    }

    pub(crate) fn supports_hw_h264_decoder() -> bool {
        static SUPPORTED: OnceLock<bool> = OnceLock::new();
        *SUPPORTED.get_or_init(|| {
            let codec = unsafe { AMediaCodec_createDecoderByType(c"video/avc".as_ptr()) };
            if codec.is_null() {
                false
            } else {
                unsafe {
                    let _ = AMediaCodec_delete(codec);
                }
                true
            }
        })
    }

    pub(crate) fn supports_hw_h265_decoder() -> bool {
        static SUPPORTED: OnceLock<bool> = OnceLock::new();
        *SUPPORTED.get_or_init(|| {
            let codec = unsafe { AMediaCodec_createDecoderByType(c"video/hevc".as_ptr()) };
            if codec.is_null() {
                false
            } else {
                unsafe {
                    let _ = AMediaCodec_delete(codec);
                }
                true
            }
        })
    }

    struct OutputBufferGuard {
        codec: *mut AMediaCodec,
        idx: Option<usize>,
    }

    impl OutputBufferGuard {
        fn release_now(&mut self) {
            if let Some(idx) = self.idx.take() {
                unsafe {
                    let _ = AMediaCodec_releaseOutputBuffer(self.codec, idx, false);
                }
            }
        }
    }

    impl Drop for OutputBufferGuard {
        fn drop(&mut self) {
            self.release_now();
        }
    }

    fn read_i32(fmt: *mut AMediaFormat, key: &CStr) -> Option<i32> {
        let mut val = 0i32;
        let ok = unsafe { AMediaFormat_getInt32(fmt, key.as_ptr(), &mut val) };
        ok.then_some(val)
    }

    fn parse_output_format(fmt: *mut AMediaFormat) -> Result<OutputFormatInfo, CodecError> {
        if fmt.is_null() {
            return Err(CodecError::H264(
                "AMediaCodec_getOutputFormat returned null".into(),
            ));
        }
        let color_format = read_i32(fmt, c"color-format").unwrap_or(0);
        let width = read_i32(fmt, c"width").unwrap_or(0).max(0) as u32;
        let height = read_i32(fmt, c"height").unwrap_or(0).max(0) as u32;
        let stride = read_i32(fmt, c"stride").unwrap_or(width as i32).max(0) as u32;
        let slice_height = read_i32(fmt, c"slice-height")
            .unwrap_or(height as i32)
            .max(0) as u32;
        let crop = match (
            read_i32(fmt, c"crop-left"),
            read_i32(fmt, c"crop-top"),
            read_i32(fmt, c"crop-right"),
            read_i32(fmt, c"crop-bottom"),
        ) {
            (Some(l), Some(t), Some(r), Some(b)) if l >= 0 && t >= 0 && r >= l && b >= t => {
                Some((l as u32, t as u32, r as u32, b as u32))
            }
            _ => None,
        };
        Ok(OutputFormatInfo {
            color_format,
            width,
            height,
            stride,
            slice_height,
            crop,
        })
    }

    /// Android hardware H.264 / H.265 decoder backed by NDK `AMediaCodec` (`libmediandk.so`).
    pub struct MediaCodecVideoDecoder {
        video_codec: VideoCodec,
        codec: Option<*mut AMediaCodec>,
        started: bool,
        configured_size: Option<(u32, u32)>,
        last_vps: Option<Vec<u8>>,
        last_sps: Option<Vec<u8>>,
        last_pps: Option<Vec<u8>>,
        last_hevc_csd0: Option<Vec<u8>>,
        output_format: Option<OutputFormatInfo>,
        pts_us: u64,
        emitted_any: bool,
    }

    impl Drop for MediaCodecVideoDecoder {
        fn drop(&mut self) {
            self.teardown();
        }
    }

    impl MediaCodecVideoDecoder {
        pub fn new() -> Result<Self, CodecError> {
            Self::new_for(VideoCodec::H264)
        }

        pub fn new_for(video_codec: VideoCodec) -> Result<Self, CodecError> {
            let mime = mime_for(video_codec);
            let codec = unsafe { AMediaCodec_createDecoderByType(mime.as_ptr()) };
            if codec.is_null() {
                return Err(CodecError::HardwareUnavailable(format!(
                    "Android MediaCodec {} decoder unavailable",
                    video_codec.label()
                )));
            }
            Ok(Self {
                video_codec,
                codec: Some(codec),
                started: false,
                configured_size: None,
                last_vps: None,
                last_sps: None,
                last_pps: None,
                last_hevc_csd0: None,
                output_format: None,
                pts_us: 0,
                emitted_any: false,
            })
        }

        fn teardown(&mut self) {
            if let Some(codec) = self.codec.take() {
                unsafe {
                    if self.started {
                        let _ = AMediaCodec_stop(codec);
                    }
                    let _ = AMediaCodec_delete(codec);
                }
            }
            self.started = false;
            self.configured_size = None;
            self.output_format = None;
            self.emitted_any = false;
            self.last_hevc_csd0 = None;
        }

        fn configure_and_start_raw(
            &mut self,
            width: u32,
            height: u32,
            csd0: &[u8],
            csd1: Option<&[u8]>,
        ) -> Result<(), CodecError> {
            if self.started {
                self.teardown();
            }
            let mime = mime_for(self.video_codec);
            let max_input = width
                .saturating_mul(height)
                .max(512 * 1024)
                .min(i32::MAX as u32) as i32;
            // Explicitly negotiate linear YUV420 formats (`NV12 = 21`, then `I420 = 19`) in
            // ByteBuffer mode so Qualcomm/MediaTek/Exynos HEVC decoders do not default to opaque
            // UBWC/compressed vendor layouts (e.g. 0x7FA30C06). Fall back to minimal default
            // configuration if a device rejects explicit `color-format` or `low-latency`.
            let attempts: [(Option<i32>, bool); 3] = [
                (Some(COLOR_FORMAT_YUV420_SEMI_PLANAR), true),
                (Some(COLOR_FORMAT_YUV420_PLANAR), true),
                (None, false),
            ];
            let mut last_err: Option<CodecError> = None;

            for (color_fmt, low_latency) in attempts {
                let codec = match self.codec {
                    Some(c) => c,
                    None => {
                        let c = unsafe { AMediaCodec_createDecoderByType(mime.as_ptr()) };
                        if c.is_null() {
                            return Err(CodecError::HardwareUnavailable(format!(
                                "Android MediaCodec {} decoder unavailable",
                                self.video_codec.label()
                            )));
                        }
                        self.codec = Some(c);
                        c
                    }
                };

                let fmt = unsafe { AMediaFormat_new() };
                if fmt.is_null() {
                    self.teardown();
                    return Err(CodecError::H264("AMediaFormat_new returned null".into()));
                }
                unsafe {
                    AMediaFormat_setString(fmt, c"mime".as_ptr(), mime.as_ptr());
                    AMediaFormat_setInt32(fmt, c"width".as_ptr(), width as i32);
                    AMediaFormat_setInt32(fmt, c"height".as_ptr(), height as i32);
                    AMediaFormat_setInt32(fmt, c"max-input-size".as_ptr(), max_input);
                    if let Some(cf) = color_fmt {
                        AMediaFormat_setInt32(fmt, c"color-format".as_ptr(), cf);
                    }
                    AMediaFormat_setBuffer(
                        fmt,
                        c"csd-0".as_ptr(),
                        csd0.as_ptr().cast(),
                        csd0.len(),
                    );
                    if let Some(c1) = csd1 {
                        AMediaFormat_setBuffer(
                            fmt,
                            c"csd-1".as_ptr(),
                            c1.as_ptr().cast(),
                            c1.len(),
                        );
                    }
                    if low_latency {
                        // Hint low-latency realtime decode (ignored cleanly on Android < 11).
                        AMediaFormat_setInt32(fmt, c"low-latency".as_ptr(), 1);
                        AMediaFormat_setInt32(fmt, c"priority".as_ptr(), 0);
                    }
                }

                let cfg_status = unsafe {
                    AMediaCodec_configure(codec, fmt, std::ptr::null_mut(), std::ptr::null_mut(), 0)
                };
                unsafe {
                    let _ = AMediaFormat_delete(fmt);
                }
                if cfg_status != media_status_t::AMEDIA_OK {
                    debug!(
                        codec = self.video_codec.label(),
                        color_format = ?color_fmt,
                        low_latency,
                        status = cfg_status.0,
                        "AMediaCodec_configure rejected attempt; trying fallback"
                    );
                    self.teardown();
                    last_err = Some(CodecError::H264(format!(
                        "AMediaCodec_configure ({}) failed: status={}",
                        self.video_codec.label(),
                        cfg_status.0
                    )));
                    continue;
                }

                let start_status = unsafe { AMediaCodec_start(codec) };
                if start_status != media_status_t::AMEDIA_OK {
                    self.teardown();
                    last_err = Some(CodecError::H264(format!(
                        "AMediaCodec_start ({}) failed: status={}",
                        self.video_codec.label(),
                        start_status.0
                    )));
                    continue;
                }

                self.started = true;
                self.configured_size = Some((width, height));
                self.output_format = None;
                self.emitted_any = false;
                info!(
                    codec = self.video_codec.label(),
                    width,
                    height,
                    color_format = ?color_fmt,
                    low_latency,
                    "Android MediaCodec decoder started"
                );
                return Ok(());
            }

            Err(last_err.unwrap_or_else(|| {
                CodecError::H264(format!(
                    "AMediaCodec_configure ({}) failed",
                    self.video_codec.label()
                ))
            }))
        }

        fn configure_and_start_h264(&mut self, sps: &[u8], pps: &[u8]) -> Result<(), CodecError> {
            let (width, height) = parse_sps_dimensions(sps).unwrap_or((1280, 720));
            self.configure_and_start_raw(width, height, sps, Some(pps))?;
            self.last_sps = Some(sps.to_vec());
            self.last_pps = Some(pps.to_vec());
            Ok(())
        }

        fn configure_and_start_hevc(
            &mut self,
            width: u32,
            height: u32,
            vps: &[u8],
            sps: &[u8],
            pps: &[u8],
        ) -> Result<(), CodecError> {
            let w = if width >= 64 { width } else { 1920 };
            let h = if height >= 64 { height } else { 1080 };
            let csd0 = build_hevc_csd0(vps, sps, pps);
            self.configure_and_start_raw(w, h, &csd0, None)?;
            self.last_vps = Some(vps.to_vec());
            self.last_sps = Some(sps.to_vec());
            self.last_pps = Some(pps.to_vec());
            self.last_hevc_csd0 = Some(csd0);
            Ok(())
        }

        fn refresh_output_format(&mut self, codec: *mut AMediaCodec) -> Result<OutputFormatInfo, CodecError> {
            let raw = unsafe { AMediaCodec_getOutputFormat(codec) };
            let parsed = parse_output_format(raw);
            if !raw.is_null() {
                unsafe {
                    let _ = AMediaFormat_delete(raw);
                }
            }
            let info = parsed?;
            debug!(
                color_format = format_args!("0x{:x}", info.color_format),
                w = info.width,
                h = info.height,
                stride = info.stride,
                slice_height = info.slice_height,
                crop = ?info.crop,
                "MediaCodec output format updated"
            );
            self.output_format = Some(info);
            Ok(info)
        }

        fn drain_latest_output(
            &mut self,
            codec: *mut AMediaCodec,
            first_timeout_us: i64,
        ) -> Result<Option<BgraFrame>, CodecError> {
            let deadline = (first_timeout_us > 0)
                .then(|| Instant::now() + Duration::from_micros(first_timeout_us as u64));
            let mut latest_guard = OutputBufferGuard { codec, idx: None };
            let mut latest_info: Option<AMediaCodecBufferInfo> = None;

            loop {
                // Only switch to non-blocking draining once we already hold a decoded frame;
                // format/buffer-changed notifications keep waiting against the original deadline.
                let timeout_us = if latest_guard.idx.is_some() {
                    0
                } else if let Some(dl) = deadline {
                    dl.saturating_duration_since(Instant::now())
                        .as_micros()
                        .min(i64::MAX as u128) as i64
                } else {
                    0
                };
                let mut info = AMediaCodecBufferInfo {
                    offset: 0,
                    size: 0,
                    presentationTimeUs: 0,
                    flags: 0,
                };
                let status = unsafe { AMediaCodec_dequeueOutputBuffer(codec, &mut info, timeout_us) };
                if status == AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize {
                    break;
                }
                if status == AMEDIACODEC_INFO_OUTPUT_FORMAT_CHANGED as isize {
                    // Release any frame queued under the previous format before refreshing geometry.
                    latest_guard.release_now();
                    latest_info = None;
                    self.refresh_output_format(codec)?;
                    continue;
                }
                if status == AMEDIACODEC_INFO_OUTPUT_BUFFERS_CHANGED as isize {
                    continue;
                }
                if status < 0 {
                    return Err(CodecError::H264(format!(
                        "AMediaCodec_dequeueOutputBuffer failed: status={status}"
                    )));
                }

                let idx = status as usize;
                if info.size <= 0 {
                    unsafe {
                        let _ = AMediaCodec_releaseOutputBuffer(codec, idx, false);
                    }
                    continue;
                }
                latest_guard.release_now();
                latest_guard.idx = Some(idx);
                latest_info = Some(info);
            }

            let (Some(idx), Some(info)) = (latest_guard.idx, latest_info) else {
                return Ok(None);
            };
            let fmt = match self.output_format {
                Some(f) => f,
                None => self.refresh_output_format(codec)?,
            };

            let mut out_cap = 0usize;
            let ptr = unsafe { AMediaCodec_getOutputBuffer(codec, idx, &mut out_cap) };
            if ptr.is_null() || info.size <= 0 || info.offset < 0 {
                return Err(CodecError::H264(format!(
                    "invalid MediaCodec output buffer (null={}, offset={}, size={})",
                    ptr.is_null(),
                    info.offset,
                    info.size
                )));
            }
            let start = info.offset as usize;
            let len = info.size as usize;
            let end = start.checked_add(len).ok_or_else(|| {
                CodecError::H264("MediaCodec output span overflow".into())
            })?;
            if end > out_cap {
                return Err(CodecError::H264(format!(
                    "MediaCodec output span [{start}..{end}] exceeds cap {out_cap}"
                )));
            }
            let bytes = unsafe { std::slice::from_raw_parts(ptr.add(start), len) };
            let frame = unpack_mediacodec_yuv_to_bgra(bytes, &fmt)?;
            latest_guard.release_now();
            self.emitted_any = true;
            Ok(Some(frame))
        }
    }

    impl VideoDecoder for MediaCodecVideoDecoder {
        fn decode(&mut self, nal_annex_b: &[u8]) -> Result<Option<BgraFrame>, CodecError> {
            self.decode_with_dims(nal_annex_b, 0, 0)
        }

        fn decode_with_dims(
            &mut self,
            nal_annex_b: &[u8],
            width: u32,
            height: u32,
        ) -> Result<Option<BgraFrame>, CodecError> {
            if nal_annex_b.is_empty() {
                return Ok(None);
            }
            // Defensively strip non-zero HEVC `max_num_reorder_pics` on incoming VPS/SPS
            // (zero-alloc no-op when already patched by the host) so Android MediaCodec never
            // holds frames inside its DPB waiting for nonexistent B-frames.
            let packet_buf: std::borrow::Cow<'_, [u8]> = if self.video_codec == VideoCodec::H265 {
                match crate::codec::patch_hevc_annex_b_zero_reorder(nal_annex_b) {
                    Some(patched) => std::borrow::Cow::Owned(patched),
                    None => std::borrow::Cow::Borrowed(nal_annex_b),
                }
            } else {
                std::borrow::Cow::Borrowed(nal_annex_b)
            };
            let nal_annex_b = packet_buf.as_ref();
            let (has_idr, has_slice, has_config) = match self.video_codec {
                VideoCodec::H264 => {
                    let pkt = extract_annex_b_info(nal_annex_b);
                    if let Some(sps) = pkt.sps.as_ref() {
                        let sps_size = parse_sps_dimensions(sps);
                        let size_changed = sps_size.is_some() && sps_size != self.configured_size;
                        if !self.started || size_changed {
                            // Require a fresh PPS when resizing so we never mix new SPS with old PPS.
                            let pps_opt = if size_changed && self.started {
                                pkt.pps.as_deref()
                            } else {
                                pkt.pps.as_deref().or(self.last_pps.as_deref())
                            };
                            if let Some(pps) = pps_opt {
                                let sps_copy = sps.clone();
                                let pps_copy = pps.to_vec();
                                self.configure_and_start_h264(&sps_copy, &pps_copy)?;
                            } else {
                                if size_changed && self.started {
                                    self.teardown();
                                    self.last_pps = None;
                                }
                                self.last_sps = Some(sps.clone());
                                return Ok(None);
                            }
                        }
                    } else if let Some(pps) = pkt.pps.as_ref() {
                        if !self.started {
                            if let Some(sps) = self.last_sps.clone() {
                                let pps_copy = pps.clone();
                                self.configure_and_start_h264(&sps, &pps_copy)?;
                            } else {
                                self.last_pps = Some(pps.clone());
                            }
                        } else {
                            self.last_pps = Some(pps.clone());
                        }
                    }
                    (
                        pkt.has_idr,
                        pkt.has_slice,
                        pkt.sps.is_some() || pkt.pps.is_some(),
                    )
                }
                VideoCodec::H265 => {
                    let pkt = extract_hevc_annex_b_info(nal_annex_b);
                    if let Some(v) = pkt.vps.as_ref() {
                        self.last_vps = Some(v.clone());
                    }
                    if let Some(s) = pkt.sps.as_ref() {
                        self.last_sps = Some(s.clone());
                    }
                    if let Some(p) = pkt.pps.as_ref() {
                        self.last_pps = Some(p.clone());
                    }
                    let has_param_sets =
                        pkt.vps.is_some() || pkt.sps.is_some() || pkt.pps.is_some();
                    let dims_changed = width >= 64
                        && height >= 64
                        && self.configured_size.is_some()
                        && self.configured_size != Some((width, height));
                    if (!self.started || dims_changed || has_param_sets)
                        && let (Some(vps), Some(sps), Some(pps)) = (
                            self.last_vps.clone(),
                            self.last_sps.clone(),
                            self.last_pps.clone(),
                        )
                    {
                        let next_csd0 = build_hevc_csd0(&vps, &sps, &pps);
                        let csd_changed = self.last_hevc_csd0.as_deref() != Some(next_csd0.as_slice());
                        if !self.started || dims_changed || csd_changed {
                            self.configure_and_start_hevc(width, height, &vps, &sps, &pps)?;
                        }
                    }
                    (pkt.has_idr, pkt.has_slice, has_param_sets)
                }
            };

            if !self.started {
                return Ok(None);
            }
            let codec = self
                .codec
                .ok_or_else(|| CodecError::H264("MediaCodec handle missing".into()))?;

            let mut drained_frame = None;
            let mut in_idx = unsafe { AMediaCodec_dequeueInputBuffer(codec, INPUT_TIMEOUT_US) };
            if in_idx == AMEDIACODEC_INFO_TRY_AGAIN_LATER as isize {
                drained_frame = self.drain_latest_output(codec, 0)?;
                in_idx = unsafe { AMediaCodec_dequeueInputBuffer(codec, INPUT_TIMEOUT_US) };
            }
            if in_idx < 0 {
                return Err(CodecError::H264(format!(
                    "AMediaCodec_dequeueInputBuffer failed: status={in_idx}"
                )));
            }
            let mut cap = 0usize;
            let ptr = unsafe { AMediaCodec_getInputBuffer(codec, in_idx as usize, &mut cap) };
            if ptr.is_null() {
                let _ = unsafe {
                    AMediaCodec_queueInputBuffer(codec, in_idx as usize, 0, 0, self.pts_us, 0)
                };
                return Err(CodecError::H264(
                    "AMediaCodec_getInputBuffer returned null".into(),
                ));
            }
            if nal_annex_b.len() > cap {
                let _ = unsafe {
                    AMediaCodec_queueInputBuffer(codec, in_idx as usize, 0, 0, self.pts_us, 0)
                };
                return Err(CodecError::H264(format!(
                    "{} packet ({} bytes) exceeds MediaCodec input buffer ({cap} bytes)",
                    self.video_codec.label(),
                    nal_annex_b.len()
                )));
            }
            unsafe {
                std::ptr::copy_nonoverlapping(nal_annex_b.as_ptr(), ptr, nal_annex_b.len());
            }
            let flags = if has_idr {
                AMEDIACODEC_BUFFER_FLAG_KEY_FRAME
            } else if !has_slice && has_config {
                AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG
            } else {
                0
            };
            self.pts_us = self.pts_us.wrapping_add(16_667);
            let q_status = unsafe {
                AMediaCodec_queueInputBuffer(
                    codec,
                    in_idx as usize,
                    0,
                    nal_annex_b.len(),
                    self.pts_us,
                    flags,
                )
            };
            if q_status != media_status_t::AMEDIA_OK {
                return Err(CodecError::H264(format!(
                    "AMediaCodec_queueInputBuffer failed: status={}",
                    q_status.0
                )));
            }

            if !has_slice {
                return Ok(None);
            }

            let wait_us = if self.emitted_any {
                STEADY_OUTPUT_TIMEOUT_US
            } else {
                FIRST_OUTPUT_TIMEOUT_US
            };
            Ok(self.drain_latest_output(codec, wait_us)?.or(drained_frame))
        }

        fn poll_output(&mut self) -> Result<Option<BgraFrame>, CodecError> {
            if !self.started {
                return Ok(None);
            }
            let Some(codec) = self.codec else {
                return Ok(None);
            };
            self.drain_latest_output(codec, 0)
        }
    }
}

#[cfg(target_os = "android")]
pub use imp::MediaCodecVideoDecoder;
#[cfg(target_os = "android")]
pub(crate) use imp::{supports_hw_h264_decoder, supports_hw_h265_decoder};
#[cfg(target_os = "android")]
pub type MediaCodecH264Decoder = MediaCodecVideoDecoder;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_annex_b_handles_3_and_4_byte_start_codes_and_idr_flag() {
        let mut pkt = Vec::new();
        pkt.extend_from_slice(&[0, 0, 1, 0x67, 0x42, 0x00, 0x1E]); // SPS (3-byte start)
        pkt.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x38, 0x80]); // PPS (4-byte start)
        pkt.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]); // IDR

        let info = extract_annex_b_info(&pkt);
        assert_eq!(
            info.sps.as_deref(),
            Some(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E][..])
        );
        assert_eq!(
            info.pps.as_deref(),
            Some(&[0, 0, 0, 1, 0x68, 0xCE, 0x38, 0x80][..])
        );
        assert!(info.has_idr);
        assert!(info.has_slice);

        // Header-only packet (SPS + PPS, no slice).
        let hdr_only = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, 0, 0, 0, 1, 0x68, 0xCE];
        let info2 = extract_annex_b_info(&hdr_only);
        assert!(info2.sps.is_some());
        assert!(info2.pps.is_some());
        assert!(!info2.has_idr);
        assert!(!info2.has_slice);
    }

    #[test]
    fn extract_hevc_annex_b_handles_vps_sps_pps_idr_and_csd0() {
        let mut pkt = Vec::new();
        // VPS (nal_type = 32 -> 0x40, 0x01)
        pkt.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01]);
        // SPS (nal_type = 33 -> 0x42, 0x01) with 3-byte start code
        pkt.extend_from_slice(&[0, 0, 1, 0x42, 0x01, 0x01, 0x60]);
        // PPS (nal_type = 34 -> 0x44, 0x01)
        pkt.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xC1, 0x73]);
        // IDR_W_RADL (nal_type = 19 -> 0x26, 0x01)
        pkt.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x09]);

        let info = extract_hevc_annex_b_info(&pkt);
        let vps = info.vps.as_deref().expect("VPS extracted");
        let sps = info.sps.as_deref().expect("SPS extracted");
        let pps = info.pps.as_deref().expect("PPS extracted");
        assert_eq!(vps, &[0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01]);
        assert_eq!(sps, &[0, 0, 0, 1, 0x42, 0x01, 0x01, 0x60]);
        assert_eq!(pps, &[0, 0, 0, 1, 0x44, 0x01, 0xC1, 0x73]);
        assert!(info.has_idr);
        assert!(info.has_slice);

        let csd0 = build_hevc_csd0(vps, sps, pps);
        assert_eq!(csd0.len(), vps.len() + sps.len() + pps.len());
        assert!(csd0.starts_with(vps));
        assert!(csd0.ends_with(pps));

        // Non-IDR TRAIL_R P-slice (nal_type = 1 -> 0x02, 0x01)
        let p_slice = [0, 0, 0, 1, 0x02, 0x01, 0xD0, 0x11];
        let p_info = extract_hevc_annex_b_info(&p_slice);
        assert!(!p_info.has_idr);
        assert!(p_info.has_slice);
        assert!(p_info.vps.is_none());
    }

    #[test]
    fn parse_sps_dimensions_matches_encoded_openh264_1080p_and_640x360() {
        use crate::codec::{EncoderConfig, OpenH264Encoder, VideoEncoder};

        for (w, h) in [(640u32, 360u32), (1920u32, 1080u32)] {
            let mut enc = OpenH264Encoder::new(EncoderConfig {
                bitrate_bps: 1_000_000,
                max_fps: 30.0,
                skip_identical_frames: false,
                preference: crate::codec::CodecPreference::SoftwareOnly,
            });
            let bgra = BgraFrame::from_tight(w, h, vec![0x80; (w * h * 4) as usize]).unwrap();
            let pkt = enc.encode(&bgra, true).unwrap().expect("IDR packet");
            let info = extract_annex_b_info(&pkt.data);
            let sps = info.sps.expect("SPS present in OpenH264 IDR");
            assert_eq!(parse_sps_dimensions(&sps), Some((w, h)));
        }
    }

    #[test]
    fn unpack_nv12_and_i420_respect_stride_slice_height_and_crop() {
        // 1920x1080 logical inside 1920x1088 padded slice_height with 2048 stride (Qualcomm-like).
        let (w, h) = (16u32, 8u32);
        let fmt_nv12 = OutputFormatInfo {
            color_format: COLOR_FORMAT_YUV420_SEMI_PLANAR,
            width: 16,
            height: 12,
            stride: 24,
            slice_height: 16,
            crop: Some((0, 0, w - 1, h - 1)),
        };
        let mut nv12 = vec![16u8; 24 * 16 + 24 * 8];
        // Fill visible Y=128, UV=(128, 128) -> neutral gray (~130, 130, 130).
        for row in 0..16 {
            for col in 0..24 {
                nv12[row * 24 + col] = 128;
            }
        }
        for b in &mut nv12[24 * 16..] {
            *b = 128;
        }
        let frame_nv12 = unpack_mediacodec_yuv_to_bgra(&nv12, &fmt_nv12).expect("NV12 decode");
        assert_eq!((frame_nv12.width, frame_nv12.height), (w, h));
        assert_eq!(frame_nv12.data.len(), (w * h * 4) as usize);
        assert!((frame_nv12.data[0] as i32 - 130).abs() <= 4);

        let fmt_i420 = OutputFormatInfo {
            color_format: COLOR_FORMAT_YUV420_PLANAR,
            ..fmt_nv12
        };
        let mut i420 = vec![128u8; 24 * 16 + 12 * 8 + 12 * 8];
        for row in 0..16 {
            for col in 0..24 {
                i420[row * 24 + col] = 128;
            }
        }
        let frame_i420 = unpack_mediacodec_yuv_to_bgra(&i420, &fmt_i420).expect("I420 decode");
        assert_eq!((frame_i420.width, frame_i420.height), (w, h));
        assert!((frame_i420.data[0] as i32 - 130).abs() <= 4);

        // Unknown vendor color format must return Err so viewer.rs falls back to OpenH264.
        let fmt_bad = OutputFormatInfo {
            color_format: 0x7F42_0888,
            ..fmt_nv12
        };
        assert!(unpack_mediacodec_yuv_to_bgra(&nv12, &fmt_bad).is_err());

        // Short buffer must return Err cleanly (never panic).
        assert!(unpack_mediacodec_yuv_to_bgra(&nv12[..10], &fmt_nv12).is_err());

        // Final-row trimmed buffer (omits unused trailing stride padding) still decodes via repack.
        let trimmed_end = 24 * 16 + 3 * 24 + w as usize;
        let trimmed = unpack_mediacodec_yuv_to_bgra(&nv12[..trimmed_end], &fmt_nv12)
            .expect("trimmed final-row NV12 decode");
        assert_eq!((trimmed.width, trimmed.height), (w, h));
        assert!((trimmed.data[0] as i32 - 130).abs() <= 4);
    }
}
