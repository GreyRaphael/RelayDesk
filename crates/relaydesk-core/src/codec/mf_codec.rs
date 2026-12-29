#![cfg(target_os = "windows")]

use crate::codec::{
    BgraFrame, CodecError, EncodedPacket, EncoderConfig, VideoDecoder, VideoEncoder,
    WallClockPtsTracker, bgra_to_nv12_packed, nv12_to_bgra, update_if_changed,
};
use bytes::Bytes;
use std::mem::ManuallyDrop;
use std::sync::Once;
use std::time::Instant;
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{HMODULE, VARIANT_BOOL};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Media::MediaFoundation::{
    CMSH264DecoderMFT, CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQualityVsSpeed,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncH264CABACEnable,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer,
    IMFActivate, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFMediaType,
    IMFSample, IMFTransform, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, METransformHaveOutput,
    METransformNeedInput, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_MPEG2_PROFILE,
    MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
    MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFSTARTUP_NOSOCKET, MFSampleExtension_CleanPoint, MFStartup,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoArea,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
    eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_PeakConstrainedVBR,
    eAVEncH264VProfile_Base, eAVEncH264VProfile_High, eAVEncH264VProfile_Main,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4,
};
use windows::core::{GUID, Interface};

#[inline]
fn align_even(v: u32) -> u32 {
    v & !1
}

#[inline]
fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

#[inline]
fn unpack_u64(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, (v & 0xFFFF_FFFF) as u32)
}

fn variant_bool(v: bool) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    boolVal: VARIANT_BOOL(if v { -1 } else { 0 }),
                },
            }),
        },
    }
}

fn variant_u32(v: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: v },
            }),
        },
    }
}

fn ensure_com_and_mf() -> Result<(), CodecError> {
    unsafe {
        // Ignore RPC_E_CHANGED_MODE if thread already initialized COM in STA/MTA.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    static MF_ONCE: Once = Once::new();
    let mut init_err: Option<String> = None;
    MF_ONCE.call_once(|| unsafe {
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) {
            init_err = Some(e.to_string());
        }
    });
    if let Some(err) = init_err {
        return Err(CodecError::HardwareUnavailable(format!(
            "MFStartup failed: {err}"
        )));
    }
    Ok(())
}

fn create_dxgi_manager()
-> Result<(ID3D11Device, ID3D11DeviceContext, IMFDXGIDeviceManager), CodecError> {
    unsafe {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let levels = [D3D_FEATURE_LEVEL_11_0];
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| CodecError::HardwareUnavailable(format!("D3D11CreateDevice failed: {e}")))?;

        let device = device
            .ok_or_else(|| CodecError::HardwareUnavailable("null D3D11 hardware device".into()))?;
        let context = context
            .ok_or_else(|| CodecError::HardwareUnavailable("null D3D11 immediate context".into()))?;

        // MSDN requires multithread protection on any D3D11 device shared with IMFDXGIDeviceManager.
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }

        let mut reset_token = 0u32;
        let mut manager: Option<IMFDXGIDeviceManager> = None;
        MFCreateDXGIDeviceManager(&mut reset_token, &mut manager).map_err(|e| {
            CodecError::HardwareUnavailable(format!("MFCreateDXGIDeviceManager failed: {e}"))
        })?;
        let manager = manager
            .ok_or_else(|| CodecError::HardwareUnavailable("null IMFDXGIDeviceManager".into()))?;

        manager
            .ResetDevice(&device, reset_token)
            .map_err(|e| CodecError::HardwareUnavailable(format!("ResetDevice failed: {e}")))?;

        Ok((device, context, manager))
    }
}

fn enumerate_hw_h264_encoder_activate() -> Result<IMFActivate, CodecError> {
    unsafe {
        let input_type = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output_type = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE
                | MFT_ENUM_FLAG_ASYNCMFT
                | MFT_ENUM_FLAG_SYNCMFT
                | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input_type),
            Some(&output_type),
            &mut activates_ptr,
            &mut count,
        )
        .map_err(|e| CodecError::HardwareUnavailable(format!("MFTEnumEx failed: {e}")))?;

        if count == 0 || activates_ptr.is_null() {
            if !activates_ptr.is_null() {
                CoTaskMemFree(Some(activates_ptr as *const _));
            }
            return Err(CodecError::HardwareUnavailable(
                "no hardware H.264 Media Foundation encoder found".into(),
            ));
        }

        let slice = std::slice::from_raw_parts_mut(activates_ptr, count as usize);
        let first = slice[0].take();
        // Release any remaining activates cleanly.
        for slot in slice.iter_mut().skip(1) {
            drop(slot.take());
        }
        CoTaskMemFree(Some(activates_ptr as *const _));

        first.ok_or_else(|| CodecError::HardwareUnavailable("empty IMFActivate slot".into()))
    }
}

fn create_sample_from_bytes(
    bytes: &[u8],
    sample_time_hns: i64,
    duration_hns: i64,
) -> Result<IMFSample, CodecError> {
    unsafe {
        let sample = MFCreateSample()
            .map_err(|e| CodecError::H264(format!("MFCreateSample failed: {e}")))?;
        let buffer = MFCreateMemoryBuffer(bytes.len() as u32)
            .map_err(|e| CodecError::H264(format!("MFCreateMemoryBuffer failed: {e}")))?;
        let mut dst_ptr = std::ptr::null_mut();
        buffer
            .Lock(&mut dst_ptr, None, None)
            .map_err(|e| CodecError::H264(format!("IMFMediaBuffer::Lock failed: {e}")))?;
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst_ptr, bytes.len());
        buffer
            .Unlock()
            .map_err(|e| CodecError::H264(format!("IMFMediaBuffer::Unlock failed: {e}")))?;
        buffer
            .SetCurrentLength(bytes.len() as u32)
            .map_err(|e| CodecError::H264(format!("SetCurrentLength failed: {e}")))?;
        sample
            .AddBuffer(&buffer)
            .map_err(|e| CodecError::H264(format!("AddBuffer failed: {e}")))?;
        let _ = sample.SetSampleTime(sample_time_hns);
        let _ = sample.SetSampleDuration(duration_hns);
        Ok(sample)
    }
}

/// Convert a Media Foundation NV12 output sample (either DXVA GPU `IMFDXGIBuffer` or CPU
/// `IMF2DBuffer` / contiguous buffer) to BGRA without losing frames when `GetCurrentLength == 0`.
fn decode_nv12_sample_to_bgra(
    sample: &IMFSample,
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    staging_cache: &mut Option<(ID3D11Texture2D, u32, u32, u32)>,
    surface_width: u32,
    surface_height: u32,
    display_width: u32,
    display_height: u32,
    stride: u32,
) -> Result<Option<BgraFrame>, CodecError> {
    if surface_width == 0 || surface_height == 0 {
        return Ok(None);
    }
    let out_w = if display_width > 0 {
        display_width.min(surface_width)
    } else {
        surface_width
    };
    let out_h = if display_height > 0 {
        display_height.min(surface_height)
    } else {
        surface_height
    };

    unsafe {
        // 1. Hardware DXVA path: `CMSH264DecoderMFT` with D3D manager outputs `IMFDXGIBuffer`
        // backed by a `D3D11_USAGE_DEFAULT` NV12 texture array; copy the decoded subresource
        // into a CPU-readable `D3D11_USAGE_STAGING` texture before mapping.
        if let Ok(first_buf) = sample.GetBufferByIndex(0) {
            if let Ok(dxgi_buf) = first_buf.cast::<IMFDXGIBuffer>() {
                let mut raw_tex: *mut std::ffi::c_void = std::ptr::null_mut();
                if dxgi_buf
                    .GetResource(&ID3D11Texture2D::IID, &mut raw_tex)
                    .is_ok()
                    && !raw_tex.is_null()
                {
                    let src_tex = ID3D11Texture2D::from_raw(raw_tex);
                    let subresource = dxgi_buf.GetSubresourceIndex().unwrap_or(0);
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    src_tex.GetDesc(&mut desc);
                    let fmt_raw = desc.Format.0 as u32;

                    let need_new = staging_cache.as_ref().is_none_or(|(_, sw, sh, sf)| {
                        *sw != desc.Width || *sh != desc.Height || *sf != fmt_raw
                    });
                    if need_new {
                        let stg_desc = D3D11_TEXTURE2D_DESC {
                            Width: desc.Width,
                            Height: desc.Height,
                            MipLevels: 1,
                            ArraySize: 1,
                            Format: desc.Format,
                            SampleDesc: DXGI_SAMPLE_DESC {
                                Count: 1,
                                Quality: 0,
                            },
                            Usage: D3D11_USAGE_STAGING,
                            BindFlags: 0,
                            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                            MiscFlags: 0,
                        };
                        let mut stg: Option<ID3D11Texture2D> = None;
                        device
                            .CreateTexture2D(&stg_desc, None, Some(&mut stg))
                            .map_err(|e| {
                                CodecError::H264(format!(
                                    "CreateTexture2D DXVA staging failed: {e}"
                                ))
                            })?;
                        let stg = stg.ok_or_else(|| {
                            CodecError::H264("null DXVA staging texture".into())
                        })?;
                        *staging_cache = Some((stg, desc.Width, desc.Height, fmt_raw));
                    }

                    let (stg, stg_w, stg_h, _) = staging_cache
                        .as_ref()
                        .ok_or_else(|| CodecError::H264("missing DXVA staging texture".into()))?;
                    context.CopySubresourceRegion(stg, 0, 0, 0, 0, &src_tex, subresource, None);

                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    context
                        .Map(stg, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .map_err(|e| CodecError::H264(format!("DXVA staging Map failed: {e}")))?;

                    let pitch = mapped.RowPitch;
                    let w = out_w.min(*stg_w);
                    let h = out_h.min(*stg_h);
                    let y_bytes = (pitch as usize) * (*stg_h as usize);
                    let uv_bytes = (pitch as usize) * ((*stg_h as usize) / 2);
                    let raw = std::slice::from_raw_parts(
                        mapped.pData as *const u8,
                        y_bytes + uv_bytes,
                    );
                    let (y, uv) = raw.split_at(y_bytes);
                    let res = nv12_to_bgra(y, pitch, uv, pitch, w, h).map(Some);
                    context.Unmap(stg, 0);
                    return res;
                }
            }

            // 2. 2D system-memory buffer path (`IMF2DBuffer::Lock2D` succeeds even when
            // `GetCurrentLength()` is 0 and gives the authoritative row pitch).
            if let Ok(buf_2d) = first_buf.cast::<IMF2DBuffer>() {
                let mut scanline0: *mut u8 = std::ptr::null_mut();
                let mut pitch_i32 = 0i32;
                if buf_2d.Lock2D(&mut scanline0, &mut pitch_i32).is_ok()
                    && !scanline0.is_null()
                    && pitch_i32 > 0
                {
                    let pitch = pitch_i32 as u32;
                    let y_bytes = (pitch as usize) * (surface_height as usize);
                    let uv_bytes = (pitch as usize) * ((surface_height as usize) / 2);
                    let raw = std::slice::from_raw_parts(scanline0, y_bytes + uv_bytes);
                    let (y, uv) = raw.split_at(y_bytes);
                    let res = nv12_to_bgra(y, pitch, uv, pitch, out_w, out_h).map(Some);
                    let _ = buf_2d.Unlock2D();
                    return res;
                }
            }
        }

        // 3. Contiguous memory buffer fallback.
        let buffer = sample
            .ConvertToContiguousBuffer()
            .map_err(|e| CodecError::H264(format!("ConvertToContiguousBuffer failed: {e}")))?;
        let mut ptr = std::ptr::null_mut();
        let mut cur_len = 0u32;
        buffer
            .Lock(&mut ptr, None, Some(&mut cur_len))
            .map_err(|e| CodecError::H264(format!("output buffer Lock failed: {e}")))?;

        let stride = stride.max(surface_width);
        let y_bytes = (stride as usize) * (surface_height as usize);
        let uv_bytes = (stride as usize) * ((surface_height as usize) / 2);
        let frame_res = if (cur_len as usize) >= y_bytes + uv_bytes {
            let raw = std::slice::from_raw_parts(ptr, cur_len as usize);
            let (y, uv) = raw.split_at(y_bytes);
            nv12_to_bgra(y, stride, &uv[..uv_bytes], stride, out_w, out_h).map(Some)
        } else {
            Ok(None)
        };
        let _ = buffer.Unlock();
        frame_res
    }
}

fn copy_sample_bytes(sample: &IMFSample) -> Result<Vec<u8>, CodecError> {
    unsafe {
        let buffer = sample
            .ConvertToContiguousBuffer()
            .map_err(|e| CodecError::H264(format!("ConvertToContiguousBuffer failed: {e}")))?;
        let mut ptr = std::ptr::null_mut();
        let mut cur_len = 0u32;
        buffer
            .Lock(&mut ptr, None, Some(&mut cur_len))
            .map_err(|e| CodecError::H264(format!("output buffer Lock failed: {e}")))?;
        let out = std::slice::from_raw_parts(ptr, cur_len as usize).to_vec();
        let _ = buffer.Unlock();
        Ok(out)
    }
}

fn set_codec_bool(codec_api: &ICodecAPI, key: &GUID, label: &str, val: bool) -> bool {
    let v = variant_bool(val);
    match unsafe { codec_api.SetValue(key, &v) } {
        Ok(()) => true,
        Err(e) => {
            debug!(prop = label, val, error = %e, "MF ICodecAPI bool property rejected");
            false
        }
    }
}

fn set_codec_u32(codec_api: &ICodecAPI, key: &GUID, label: &str, val: u32) -> bool {
    let v = variant_u32(val);
    match unsafe { codec_api.SetValue(key, &v) } {
        Ok(()) => true,
        Err(e) => {
            debug!(prop = label, val, error = %e, "MF ICodecAPI u32 property rejected");
            false
        }
    }
}

fn apply_mf_bitrate(codec_api: &ICodecAPI, prev_bps: u32, bitrate_bps: u32) {
    let max_bps = bitrate_bps.saturating_mul(3) / 2;
    let vbv_bytes = (bitrate_bps / 16).clamp(64 * 1024, 1024 * 1024);
    if bitrate_bps >= prev_bps {
        // Raise ceiling before mean so strict QSV/NVENC MFTs never reject mean > old max.
        let _ = set_codec_u32(
            codec_api,
            &CODECAPI_AVEncCommonMaxBitRate,
            "MaxBitRate",
            max_bps,
        );
        let _ = set_codec_u32(
            codec_api,
            &CODECAPI_AVEncCommonMeanBitRate,
            "MeanBitRate",
            bitrate_bps,
        );
    } else {
        // Lower mean before ceiling so strict MFTs never reject max < old mean.
        let _ = set_codec_u32(
            codec_api,
            &CODECAPI_AVEncCommonMeanBitRate,
            "MeanBitRate",
            bitrate_bps,
        );
        let _ = set_codec_u32(
            codec_api,
            &CODECAPI_AVEncCommonMaxBitRate,
            "MaxBitRate",
            max_bps,
        );
    }
    let _ = set_codec_u32(
        codec_api,
        &CODECAPI_AVEncCommonBufferSize,
        "BufferSize",
        vbv_bytes,
    );
}

struct ProbedMfEncoder {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    manager: IMFDXGIDeviceManager,
    activate: IMFActivate,
}

struct ActiveMfEncoder {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    manager: IMFDXGIDeviceManager,
    transform: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    codec_api: Option<ICodecAPI>,
    provides_samples: bool,
    output_buf_size: u32,
    width: u32,
    height: u32,
    pts: WallClockPtsTracker,
    /// Unfulfilled `METransformNeedInput` credits emitted by async HW MFTs (must be honored 1:1
    /// with `ProcessInput` to avoid deadlocking `GetEvent(0)`).
    pending_need_input: usize,
}

/// Hardware H.264 encoder backed by Windows Media Foundation (NVENC / Intel QSV / AMD AMF).
pub struct MfH264Encoder {
    cfg: EncoderConfig,
    /// Retained D3D11 device + MFT activate from `new()` so first activation avoids repeating
    /// `D3D11CreateDevice` and `MFTEnumEx`.
    probed: Option<ProbedMfEncoder>,
    active: Option<ActiveMfEncoder>,
    last_frame: Vec<u8>,
    tight_bgra: Vec<u8>,
    nv12_buf: Vec<u8>,
    nv12_valid: bool,
}

impl MfH264Encoder {
    pub fn new(cfg: EncoderConfig) -> Result<Self, CodecError> {
        ensure_com_and_mf()?;
        // Probe D3D11 + hardware H.264 encoder MFT once and keep both handles for first
        // activation instead of discarding and repeating ~140ms of init on frame 1.
        let (device, context, manager) = create_dxgi_manager()?;
        let activate = enumerate_hw_h264_encoder_activate()?;
        info!("detected Windows Media Foundation hardware H.264 encoder");
        Ok(Self {
            cfg,
            probed: Some(ProbedMfEncoder {
                device,
                context,
                manager,
                activate,
            }),
            active: None,
            last_frame: Vec::new(),
            tight_bgra: Vec::new(),
            nv12_buf: Vec::new(),
            nv12_valid: false,
        })
    }

    fn ensure_encoder(&mut self, width: u32, height: u32) -> Result<(), CodecError> {
        if let Some(a) = &self.active
            && a.width == width
            && a.height == height
        {
            return Ok(());
        }

        // Reuse the probed D3D11 device/MFT on initial setup, and reuse the D3D11 device/DXGI
        // manager across resolution or monitor changes after releasing the old MFT transform.
        let (device, context, manager, activate) = if let Some(probed) = self.probed.take() {
            (
                probed.device,
                probed.context,
                probed.manager,
                probed.activate,
            )
        } else if let Some(old) = self.active.take() {
            let ActiveMfEncoder {
                device,
                context,
                manager,
                transform,
                event_gen,
                codec_api,
                ..
            } = old;
            drop(event_gen);
            drop(codec_api);
            drop(transform);
            let activate = enumerate_hw_h264_encoder_activate()?;
            (device, context, manager, activate)
        } else {
            let (device, context, manager) = create_dxgi_manager()?;
            let activate = enumerate_hw_h264_encoder_activate()?;
            (device, context, manager, activate)
        };

        unsafe {
            let transform: IMFTransform = activate
                .ActivateObject()
                .map_err(|e| CodecError::H264(format!("ActivateObject H.264 MFT failed: {e}")))?;

            let mut is_async = false;
            if let Ok(attrs) = transform.GetAttributes() {
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    is_async = true;
                    let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
                }
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }

            let manager_unknown: windows::core::IUnknown = manager
                .cast()
                .map_err(|e| CodecError::H264(format!("cast DXGI manager failed: {e}")))?;
            let _ = transform.ProcessMessage(
                MFT_MESSAGE_SET_D3D_MANAGER,
                manager_unknown.as_raw() as usize,
            );

            let fps = (self.cfg.max_fps.round() as u32).clamp(1, 120);
            // Remote desktop runs on reliable TCP/WSS, so avoid 2-second periodic IDR spikes
            // (which cause breathing blur and relay queue bursts); rely on explicit `force_idr`.
            let long_gop = (fps * 60).clamp(600, 3600);
            let codec_api: Option<ICodecAPI> = transform.cast().ok();
            let mut rc_label = "default";
            if let Some(api) = &codec_api {
                let _ = set_codec_bool(api, &CODECAPI_AVLowLatencyMode, "LowLatencyMode", true);
                if set_codec_u32(
                    api,
                    &CODECAPI_AVEncCommonRateControlMode,
                    "RateControlMode(PeakConstrainedVBR)",
                    eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32,
                ) {
                    rc_label = "PeakConstrainedVBR";
                } else if set_codec_u32(
                    api,
                    &CODECAPI_AVEncCommonRateControlMode,
                    "RateControlMode(CBR)",
                    eAVEncCommonRateControlMode_CBR.0 as u32,
                ) {
                    rc_label = "CBR";
                }
                apply_mf_bitrate(api, 0, self.cfg.bitrate_bps);
                let _ = set_codec_u32(api, &CODECAPI_AVEncMPVGOPSize, "GOPSize", long_gop);
                // Keep B-frames disabled so Main/High Profile adds zero reordering delay.
                let _ = set_codec_u32(
                    api,
                    &CODECAPI_AVEncMPVDefaultBPictureCount,
                    "DefaultBPictureCount",
                    0,
                );
                let _ = set_codec_bool(api, &CODECAPI_AVEncH264CABACEnable, "H264CABAC", true);
                let _ = set_codec_u32(
                    api,
                    &CODECAPI_AVEncCommonQualityVsSpeed,
                    "QualityVsSpeed",
                    70,
                );
            }

            // Media Foundation H.264 encoders require configuring OUTPUT type BEFORE INPUT type.
            // Prefer High -> Main (CABAC + 8x8 transform = 15-25% sharper text per bit) and
            // fall back cleanly to Base only if a driver rejects higher profiles.
            let profile_candidates = [
                ("High", eAVEncH264VProfile_High.0 as u32),
                ("Main", eAVEncH264VProfile_Main.0 as u32),
                ("Base", eAVEncH264VProfile_Base.0 as u32),
            ];
            let mut selected_profile = "Base";
            let mut last_out_err = None;
            for (profile_name, profile_val) in profile_candidates {
                let out_type = MFCreateMediaType()
                    .map_err(|e| CodecError::H264(format!("MFCreateMediaType output failed: {e}")))?;
                out_type
                    .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                    .map_err(|e| CodecError::H264(e.to_string()))?;
                out_type
                    .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                    .map_err(|e| CodecError::H264(e.to_string()))?;
                out_type
                    .SetUINT32(&MF_MT_AVG_BITRATE, self.cfg.bitrate_bps)
                    .map_err(|e| CodecError::H264(e.to_string()))?;
                out_type
                    .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                    .map_err(|e| CodecError::H264(e.to_string()))?;
                out_type
                    .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
                    .map_err(|e| CodecError::H264(e.to_string()))?;
                out_type
                    .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
                    .map_err(|e| CodecError::H264(e.to_string()))?;
                let _ = out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, profile_val);
                match transform.SetOutputType(0, &out_type, 0) {
                    Ok(()) => {
                        selected_profile = profile_name;
                        last_out_err = None;
                        break;
                    }
                    Err(e) => {
                        debug!(
                            profile = profile_name,
                            error = %e,
                            "MF H.264 SetOutputType rejected profile; trying fallback"
                        );
                        last_out_err = Some(e);
                    }
                }
            }
            if let Some(e) = last_out_err {
                return Err(CodecError::H264(format!("SetOutputType H.264 failed: {e}")));
            }

            let in_type = MFCreateMediaType()
                .map_err(|e| CodecError::H264(format!("MFCreateMediaType input failed: {e}")))?;
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| CodecError::H264(e.to_string()))?;
            in_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                .map_err(|e| CodecError::H264(e.to_string()))?;
            in_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| CodecError::H264(e.to_string()))?;
            in_type
                .SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height))
                .map_err(|e| CodecError::H264(e.to_string()))?;
            in_type
                .SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1))
                .map_err(|e| CodecError::H264(e.to_string()))?;
            transform
                .SetInputType(0, &in_type, 0)
                .map_err(|e| CodecError::H264(format!("SetInputType NV12 failed: {e}")))?;

            // Re-assert bitrate/GOP after media type negotiation because some Intel QSV / AMD
            // AMF MFTs reset ICodecAPI rate-control targets when SetOutputType/SetInputType runs.
            if let Some(api) = &codec_api {
                apply_mf_bitrate(api, 0, self.cfg.bitrate_bps);
                let _ = set_codec_u32(api, &CODECAPI_AVEncMPVGOPSize, "GOPSize", long_gop);
            }

            let out_info = transform
                .GetOutputStreamInfo(0)
                .map_err(|e| CodecError::H264(format!("GetOutputStreamInfo failed: {e}")))?;
            let provides_samples = (out_info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                != 0;

            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| CodecError::H264(format!("BEGIN_STREAMING failed: {e}")))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| CodecError::H264(format!("START_OF_STREAM failed: {e}")))?;

            let event_gen = if is_async {
                Some(transform.cast().map_err(|e| {
                    CodecError::H264(format!("async MFT missing IMFMediaEventGenerator: {e}"))
                })?)
            } else {
                None
            };

            info!(
                width,
                height,
                is_async,
                profile = selected_profile,
                rc = rc_label,
                gop = long_gop,
                "Media Foundation H.264 HW encoder ready"
            );
            self.last_frame.clear();
            self.nv12_valid = false;
            self.active = Some(ActiveMfEncoder {
                device,
                context,
                manager,
                transform,
                event_gen,
                codec_api,
                provides_samples,
                output_buf_size: out_info.cbSize.max(512 * 1024),
                width,
                height,
                pts: WallClockPtsTracker::new(self.cfg.max_fps),
                pending_need_input: 0,
            });
            Ok(())
        }
    }

    fn encode_current_nv12(&mut self, force_idr: bool) -> Result<Option<EncodedPacket>, CodecError> {
        let active = self
            .active
            .as_mut()
            .ok_or_else(|| CodecError::H264("MF encoder missing".into()))?;
        let (sample_time, duration_hns) = active.pts.next_sample_timing(Instant::now());

        if force_idr
            && let Some(api) = &active.codec_api
        {
            let _ = set_codec_u32(api, &CODECAPI_AVEncVideoForceKeyFrame, "ForceKeyFrame", 1);
        }

        let input_sample = create_sample_from_bytes(&self.nv12_buf, sample_time, duration_hns)?;

        unsafe {
            if let Some(ev_gen) = active.event_gen.clone() {
                // Async hardware MFT: honor every `METransformNeedInput` 1:1 with `ProcessInput`.
                // Never discard a second `METransformNeedInput` while waiting for output — doing so
                // permanently deadlocks hardware MFTs that buffer 2+ frames to prime their pipeline.
                let mut fed = false;
                let mut pending_out: Option<EncodedPacket> = None;
                if active.pending_need_input > 0 {
                    active.pending_need_input -= 1;
                    active
                        .transform
                        .ProcessInput(0, &input_sample, 0)
                        .map_err(|e| CodecError::H264(format!("MFT ProcessInput failed: {e}")))?;
                    fed = true;
                }

                for _ in 0..16 {
                    let ev = ev_gen
                        .GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0))
                        .map_err(|e| CodecError::H264(format!("MFT GetEvent failed: {e}")))?;
                    let ev_type = ev
                        .GetType()
                        .map_err(|e| CodecError::H264(format!("IMFMediaEvent::GetType failed: {e}")))?;
                    if ev_type == METransformNeedInput.0 as u32 {
                        if !fed {
                            active
                                .transform
                                .ProcessInput(0, &input_sample, 0)
                                .map_err(|e| {
                                    CodecError::H264(format!("MFT ProcessInput failed: {e}"))
                                })?;
                            fed = true;
                            if let Some(pkt) = pending_out.take() {
                                return Ok(Some(pkt));
                            }
                        } else {
                            // MFT wants another input frame before emitting output; credit it and
                            // return so the caller feeds the next frame without deadlocking.
                            active.pending_need_input += 1;
                            return Ok(pending_out);
                        }
                    } else if ev_type == METransformHaveOutput.0 as u32 {
                        if let Some(pkt) = pull_encoded_output(active)? {
                            if fed {
                                return Ok(Some(pkt));
                            }
                            pending_out = Some(pkt);
                        }
                    }
                }
                Ok(pending_out)
            } else {
                // Synchronous MFT.
                active
                    .transform
                    .ProcessInput(0, &input_sample, 0)
                    .map_err(|e| CodecError::H264(format!("sync MFT ProcessInput failed: {e}")))?;
                pull_encoded_output(active)
            }
        }
    }
}

impl VideoEncoder for MfH264Encoder {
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

        let resolution_changed = self
            .active
            .as_ref()
            .is_none_or(|a| a.width != w || a.height != h);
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

        self.encode_current_nv12(force_idr || resolution_changed)
    }

    fn encode_repeat(&mut self, frame: &BgraFrame) -> Result<Option<EncodedPacket>, CodecError> {
        let w = align_even(frame.width);
        let h = align_even(frame.height);
        if self.nv12_valid
            && self
                .active
                .as_ref()
                .is_some_and(|a| a.width == w && a.height == h)
        {
            return self.encode_current_nv12(false);
        }
        self.encode(frame, false)
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) {
        let prev_bps = self.cfg.bitrate_bps;
        self.cfg.bitrate_bps = bitrate_bps;
        if let Some(active) = &self.active
            && let Some(api) = &active.codec_api
        {
            apply_mf_bitrate(api, prev_bps, bitrate_bps);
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

    fn is_async_pipeline(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|a| a.event_gen.is_some())
    }
}

unsafe fn pull_encoded_output(active: &ActiveMfEncoder) -> Result<Option<EncodedPacket>, CodecError> {
    let pre_sample = if active.provides_samples {
        None
    } else {
        let s = unsafe { MFCreateSample() }
            .map_err(|e| CodecError::H264(format!("MFCreateSample out failed: {e}")))?;
        let b = unsafe { MFCreateMemoryBuffer(active.output_buf_size) }
            .map_err(|e| CodecError::H264(format!("MFCreateMemoryBuffer out failed: {e}")))?;
        unsafe { s.AddBuffer(&b) }
            .map_err(|e| CodecError::H264(format!("AddBuffer out failed: {e}")))?;
        Some(s)
    };

    let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
        dwStreamID: 0,
        pSample: ManuallyDrop::new(pre_sample),
        dwStatus: 0,
        pEvents: ManuallyDrop::new(None),
    }];
    let mut status = 0u32;

    let res = unsafe { active.transform.ProcessOutput(0, &mut out_buf, &mut status) };
    let [out] = out_buf;
    let sample_opt = ManuallyDrop::into_inner(out.pSample);
    let _events_opt = ManuallyDrop::into_inner(out.pEvents);

    match res {
        Ok(()) => {
            let Some(sample) = sample_opt else {
                return Ok(None);
            };
            let keyframe =
                unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
            let data = copy_sample_bytes(&sample)?;
            if data.is_empty() {
                return Ok(None);
            }
            Ok(Some(EncodedPacket {
                width: active.width,
                height: active.height,
                keyframe,
                data: Bytes::from(data),
            }))
        }
        Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
        Err(e) => Err(CodecError::H264(format!("MFT ProcessOutput failed: {e}"))),
    }
}

/// Hardware-accelerated H.264 decoder backed by Windows Media Foundation (`CMSH264DecoderMFT` + DXVA).
pub struct MfH264Decoder {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    _manager: IMFDXGIDeviceManager,
    transform: IMFTransform,
    staging_cache: Option<(ID3D11Texture2D, u32, u32, u32)>,
    provides_samples: bool,
    output_buf_size: u32,
    width: u32,
    height: u32,
    display_width: u32,
    display_height: u32,
    stride: u32,
    sample_index: i64,
}

impl MfH264Decoder {
    pub fn new() -> Result<Self, CodecError> {
        ensure_com_and_mf()?;
        unsafe {
            let (device, context, manager) = create_dxgi_manager()?;
            let transform: IMFTransform =
                CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER).map_err(|e| {
                    CodecError::HardwareUnavailable(format!(
                        "CoCreateInstance CMSH264DecoderMFT failed: {e}"
                    ))
                })?;

            if let Ok(attrs) = transform.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            if let Ok(api) = transform.cast::<ICodecAPI>() {
                let _ = set_codec_bool(
                    &api,
                    &CODECAPI_AVLowLatencyMode,
                    "DecoderLowLatencyMode",
                    true,
                );
            }

            let manager_unknown: windows::core::IUnknown = manager
                .cast()
                .map_err(|e| CodecError::HardwareUnavailable(e.to_string()))?;
            transform
                .ProcessMessage(
                    MFT_MESSAGE_SET_D3D_MANAGER,
                    manager_unknown.as_raw() as usize,
                )
                .map_err(|e| {
                    CodecError::HardwareUnavailable(format!(
                        "DXVA D3D manager bind failed on CMSH264DecoderMFT: {e}"
                    ))
                })?;

            let in_type = MFCreateMediaType()
                .map_err(|e| CodecError::H264(format!("MFCreateMediaType dec in failed: {e}")))?;
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| CodecError::H264(e.to_string()))?;
            in_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(|e| CodecError::H264(e.to_string()))?;
            transform
                .SetInputType(0, &in_type, 0)
                .map_err(|e| CodecError::H264(format!("decoder SetInputType failed: {e}")))?;

            let mut dec = Self {
                device,
                context,
                _manager: manager,
                transform,
                staging_cache: None,
                provides_samples: true,
                output_buf_size: 4 * 1024 * 1024,
                width: 0,
                height: 0,
                display_width: 0,
                display_height: 0,
                stride: 0,
                sample_index: 0,
            };
            dec.select_nv12_output_type()?;
            dec.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| CodecError::H264(e.to_string()))?;
            dec.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| CodecError::H264(e.to_string()))?;

            info!("Windows Media Foundation DXVA H.264 hardware decoder initialized");
            Ok(dec)
        }
    }

    fn select_nv12_output_type(&mut self) -> Result<(), CodecError> {
        unsafe {
            let mut idx = 0u32;
            let chosen: IMFMediaType = loop {
                let candidate = self
                    .transform
                    .GetOutputAvailableType(0, idx)
                    .map_err(|e| {
                        CodecError::H264(format!("no NV12 output type on H.264 decoder: {e}"))
                    })?;
                if candidate.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                    break candidate;
                }
                idx += 1;
            };

            self.transform
                .SetOutputType(0, &chosen, 0)
                .map_err(|e| CodecError::H264(format!("decoder SetOutputType NV12 failed: {e}")))?;

            let current = self.transform.GetOutputCurrentType(0).unwrap_or(chosen);
            if let Ok(packed) = current.GetUINT64(&MF_MT_FRAME_SIZE) {
                let (w, h) = unpack_u64(packed);
                self.width = w;
                self.height = h;
                self.display_width = w;
                self.display_height = h;
            }
            // Honor macroblock crop aperture (e.g. 1920x1088 surface displaying 1920x1080).
            let mut area = MFVideoArea::default();
            let area_slice = std::slice::from_raw_parts_mut(
                (&mut area as *mut MFVideoArea).cast::<u8>(),
                std::mem::size_of::<MFVideoArea>(),
            );
            if current
                .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, area_slice, None)
                .is_ok()
                && area.Area.cx > 0
                && area.Area.cy > 0
            {
                self.display_width = area.Area.cx as u32;
                self.display_height = area.Area.cy as u32;
            }
            self.stride = current
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .ok()
                .map(|s| (s as i32).unsigned_abs())
                .filter(|&s| s >= self.width)
                .unwrap_or(self.width);

            if let Ok(info) = self.transform.GetOutputStreamInfo(0) {
                self.provides_samples = (info.dwFlags
                    & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                    != 0;
                if info.cbSize > 0 {
                    self.output_buf_size = info.cbSize;
                }
            }
            debug!(
                w = self.width,
                h = self.height,
                disp_w = self.display_width,
                disp_h = self.display_height,
                stride = self.stride,
                "MF decoder output type set"
            );
            Ok(())
        }
    }
}

impl VideoDecoder for MfH264Decoder {
    fn decode(&mut self, nal_annex_b: &[u8]) -> Result<Option<BgraFrame>, CodecError> {
        if nal_annex_b.is_empty() {
            return Ok(None);
        }
        let duration_hns = 333_333i64;
        let sample_time = self.sample_index * duration_hns;
        self.sample_index += 1;

        let input = create_sample_from_bytes(nal_annex_b, sample_time, duration_hns)?;
        unsafe {
            if let Err(e) = self.transform.ProcessInput(0, &input, 0) {
                warn!(error = %e, "MF decoder ProcessInput rejected; flushing");
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                return Err(CodecError::H264(format!("MF decoder ProcessInput failed: {e}")));
            }

            let mut latest_frame: Option<BgraFrame> = None;
            for _ in 0..8 {
                let pre_sample = if self.provides_samples {
                    None
                } else {
                    let s = MFCreateSample()
                        .map_err(|e| CodecError::H264(format!("MFCreateSample dec out: {e}")))?;
                    let b = MFCreateMemoryBuffer(self.output_buf_size)
                        .map_err(|e| CodecError::H264(format!("MFCreateMemoryBuffer dec out: {e}")))?;
                    s.AddBuffer(&b)
                        .map_err(|e| CodecError::H264(format!("AddBuffer dec out: {e}")))?;
                    Some(s)
                };

                let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(pre_sample),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;

                let res = self.transform.ProcessOutput(0, &mut out_buf, &mut status);
                let [out] = out_buf;
                let sample_opt = ManuallyDrop::into_inner(out.pSample);
                let _events_opt = ManuallyDrop::into_inner(out.pEvents);

                match res {
                    Ok(()) => {
                        if let Some(sample) = sample_opt {
                            if let Some(frame) = decode_nv12_sample_to_bgra(
                                &sample,
                                &self.device,
                                &self.context,
                                &mut self.staging_cache,
                                self.width,
                                self.height,
                                self.display_width,
                                self.display_height,
                                self.stride,
                            )? {
                                latest_frame = Some(frame);
                            }
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.select_nv12_output_type()?;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) => {
                        return Err(CodecError::H264(format!("MF decoder ProcessOutput failed: {e}")));
                    }
                }
            }
            Ok(latest_frame)
        }
    }
}
