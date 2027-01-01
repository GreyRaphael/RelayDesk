use super::{BgraFrame, CodecError};
use yuvutils_rs::{
    BufferStoreMut, YuvBiPlanarImage, YuvBiPlanarImageMut, YuvConversionMode, YuvRange,
    YuvStandardMatrix, bgra_to_yuv_nv12, yuv_nv12_to_bgra,
};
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

/// Borrowed planar YUV420 view with per-plane row strides.
#[cfg(target_os = "windows")]
pub(crate) struct Yuv420Planes<'a> {
    pub(crate) y: &'a [u8],
    pub(crate) y_stride: u32,
    pub(crate) u: &'a [u8],
    pub(crate) u_stride: u32,
    pub(crate) v: &'a [u8],
    pub(crate) v_stride: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) full_range: bool,
}

/// Reusable tight-row scratch buffers for strided YUV420 decoding.
#[cfg(target_os = "windows")]
#[derive(Default)]
pub(crate) struct Yuv420Scratch {
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

/// Convert planar YUV420 (`y`, `u`, `v`) with arbitrary row strides to tightly packed BGRA.
#[cfg(target_os = "windows")]
pub(crate) fn yuv420_to_bgra_planes(
    planes: Yuv420Planes<'_>,
    scratch: &mut Yuv420Scratch,
) -> Result<BgraFrame, CodecError> {
    use yuvutils_rs::{YuvPlanarImage, yuv420_to_bgra};
    let w = planes.width & !1;
    let h = planes.height & !1;
    if w == 0 || h == 0 {
        return Err(CodecError::InvalidDimensions {
            width: planes.width,
            height: planes.height,
        });
    }
    let row_w = w as usize;
    let y_rows = h as usize;
    let uv_row_w = row_w / 2;
    let uv_rows = y_rows / 2;

    let (y_plane, eff_y_stride) = prepare_nv12_plane(
        planes.y,
        planes.y_stride,
        row_w,
        y_rows,
        false,
        "Y",
        Some(&mut scratch.y),
    )?;
    let (u_plane, eff_u_stride) = prepare_nv12_plane(
        planes.u,
        planes.u_stride,
        uv_row_w,
        uv_rows,
        true,
        "U",
        Some(&mut scratch.u),
    )?;
    let (v_plane, eff_v_stride) = prepare_nv12_plane(
        planes.v,
        planes.v_stride,
        uv_row_w,
        uv_rows,
        true,
        "V",
        Some(&mut scratch.v),
    )?;

    let planar = YuvPlanarImage {
        y_plane: y_plane.as_ref(),
        y_stride: eff_y_stride,
        u_plane: u_plane.as_ref(),
        u_stride: eff_u_stride,
        v_plane: v_plane.as_ref(),
        v_stride: eff_v_stride,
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
    let range = if planes.full_range {
        YuvRange::Full
    } else {
        YuvRange::Limited
    };
    yuv420_to_bgra(
        &planar,
        &mut bgra,
        bgra_stride as u32,
        range,
        YuvStandardMatrix::Bt601,
    )
    .map_err(|e| CodecError::YuvConversion(format!("{e:?}")))?;

    Ok(BgraFrame {
        width: w,
        height: h,
        stride: bgra_stride,
        data: bgra,
    })
}
