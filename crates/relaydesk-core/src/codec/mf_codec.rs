#![cfg(target_os = "windows")]

use crate::codec::{
    AnnexBParamSetInjector, BgraFrame, CodecError, EncodedPacket, EncoderConfig, VideoCodec,
    VideoDecoder, VideoEncoder, WallClockPtsTracker, bgra_to_nv12_packed, mf_encoder_min_qp,
    nv12_to_bgra_with_scratch, recommended_mf_output_buf_size, update_if_changed,
};
use bytes::Bytes;
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{HMODULE, VARIANT_BOOL};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH265DecoderMFT, CMSH264DecoderMFT, CODECAPI_AVEncCommonBufferSize,
    CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncH264CABACEnable, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVEncVideoMinQP,
    CODECAPI_AVLowLatencyMode, CODECAPI_AVScenarioInfo, ICodecAPI, IMF2DBuffer, IMF2DBuffer2,
    IMFActivate, IMFAsyncCallback, IMFAsyncResult, IMFDXGIBuffer, IMFDXGIDeviceManager,
    IMFMediaBuffer, IMFMediaEvent, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFShutdown,
    IMFTransform, MEError, METransformHaveOutput, METransformNeedInput, MF_E_BUFFERTOOSMALL,
    MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_MPEG2_PROFILE,
    MF_MT_SAMPLE_SIZE, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION,
    MF2DBuffer_LockFlags_Read, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFSTARTUP_NOSOCKET, MFSampleExtension_CleanPoint, MFStartup,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoArea, MFVideoFormat_H264, MFVideoFormat_HEVC,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, eAVEncCommonRateControlMode_CBR,
    eAVEncCommonRateControlMode_PeakConstrainedVBR, eAVEncH264VProfile_Base,
    eAVEncH264VProfile_High, eAVEncH264VProfile_Main, eAVEncH265VProfile_Main_420_8,
    eAVScenarioInfo_DisplayRemoting,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4,
};
#[cfg(feature = "host")]
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
use windows::core::{GUID, HRESULT, Interface, PWSTR};

/// Maximum wall-clock time to wait on event-driven `BeginGetEvent` per steady-state encode call.
const ASYNC_MFT_EVENT_TIMEOUT: Duration = Duration::from_millis(500);
/// Extended timeout for the very first frame of a freshly activated hardware MFT (some GPUs such
/// as Glenfly take ~500-520ms on frame #0 VPU initialization before dropping to ~5-20ms).
const ASYNC_MFT_FIRST_FRAME_TIMEOUT: Duration = Duration::from_millis(1500);
const MAX_ASYNC_MFT_EVENTS_PER_CALL: usize = 64;
/// Startup bitrate used when pre-priming a standby HW encoder (matches host `INITIAL_IDR_MAX_BPS`).
#[cfg(feature = "host")]
const STANDBY_PRIME_BITRATE_BPS: u32 = 1_500_000;
#[cfg(feature = "host")]
const STANDBY_PRIME_FPS: f32 = 30.0;

/// Controlled `Send` wrapper for MTA (`COINIT_MULTITHREADED`) COM interfaces that are either
/// free-threaded/agile (`IMFDXGIDeviceManager`, `IMFAsyncResult`, unactivated `IMFActivate`)
/// or protected via `ID3D11Multithread::SetMultithreadProtected(true)` (`ID3D11Device`,
/// `ID3D11DeviceContext`). Always synchronized by a `Mutex` or transferred exclusively.
struct SendCom<T>(T);

// SAFETY: Every interface wrapped in `SendCom` is initialized in MTA (`ensure_com_and_mf`) and
// either multithread-protected (D3D11) or free-threaded by Media Foundation contract.
unsafe impl<T> Send for SendCom<T> {}

type AsyncEventSlot = Arc<(Mutex<Option<SendCom<IMFAsyncResult>>>, Condvar)>;

// `windows-implement 0.60` generates `unsafe fn Release`/`GetTrustLevel` without inner `unsafe`
// blocks, which triggers Rust 2024's `unsafe_op_in_unsafe_fn` lint under `-D warnings`.
#[allow(dead_code, unsafe_op_in_unsafe_fn, clippy::all)]
mod async_cb {
    use super::{AsyncEventSlot, SendCom};
    use windows::Win32::Foundation::E_NOTIMPL;
    use windows::Win32::Media::MediaFoundation::{
        IMFAsyncCallback, IMFAsyncCallback_Impl, IMFAsyncResult,
    };
    use windows::core::Ref;

    #[windows_core::implement(IMFAsyncCallback)]
    pub(super) struct MfEventCallback {
        pub(super) slot: AsyncEventSlot,
    }

    impl IMFAsyncCallback_Impl for MfEventCallback_Impl {
        fn GetParameters(
            &self,
            _pdwflags: *mut u32,
            _pdwqueue: *mut u32,
        ) -> windows::core::Result<()> {
            Err(E_NOTIMPL.into())
        }

        fn Invoke(&self, result: Ref<'_, IMFAsyncResult>) -> windows::core::Result<()> {
            if let Some(res) = result.cloned() {
                let (lock, cvar) = &*self.slot;
                let mut guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *guard = Some(SendCom(res));
                cvar.notify_one();
            }
            Ok(())
        }
    }
}

/// Event-driven async MFT event waiter (`BeginGetEvent` + `Condvar::wait_timeout`).
/// Eliminates per-frame `sleep(1~2ms)` oversleep and older-Windows 15.6ms timer jitter while
/// preserving a hard wall-clock timeout and holding zero references back to the MFT inside the
/// callback (preventing COM reference cycles).
struct MfAsyncEventWaiter {
    ev_gen: IMFMediaEventGenerator,
    callback: IMFAsyncCallback,
    slot: AsyncEventSlot,
    armed: bool,
}

impl MfAsyncEventWaiter {
    fn new(ev_gen: IMFMediaEventGenerator) -> Self {
        let slot: AsyncEventSlot = Arc::new((Mutex::new(None), Condvar::new()));
        let callback: IMFAsyncCallback = async_cb::MfEventCallback {
            slot: Arc::clone(&slot),
        }
        .into();
        Self {
            ev_gen,
            callback,
            slot,
            armed: false,
        }
    }

    fn next_event(&mut self, deadline: Instant) -> Result<Option<IMFMediaEvent>, CodecError> {
        if !self.armed {
            unsafe {
                self.ev_gen
                    .BeginGetEvent(&self.callback, None)
                    .map_err(|e| CodecError::H264(format!("MFT BeginGetEvent failed: {e}")))?;
            }
            self.armed = true;
        }

        let result = {
            let (lock, cvar) = &*self.slot;
            let mut guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if let Some(res) = guard.take() {
                    break Some(res);
                }
                let now = Instant::now();
                if now >= deadline {
                    break None;
                }
                let (next_guard, wait_res) = cvar
                    .wait_timeout(guard, deadline.saturating_duration_since(now))
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard = next_guard;
                if let Some(res) = guard.take() {
                    break Some(res);
                }
                if wait_res.timed_out() {
                    break None;
                }
            }
        };

        let Some(res) = result else {
            return Ok(None);
        };
        self.armed = false;
        let ev = unsafe {
            self.ev_gen
                .EndGetEvent(&res.0)
                .map_err(|e| CodecError::H264(format!("MFT EndGetEvent failed: {e}")))?
        };
        Ok(Some(ev))
    }
}

struct SharedHwCache {
    /// Standby pre-primed hardware encoder MFT (system-memory NV12 mode, no D3D manager bound)
    /// with cached frame #0 parameter sets (`VPS+SPS+PPS` for H.265, `SPS+PPS` for H.264).
    standby_primed: Option<SendCom<ActiveMfEncoder>>,
    /// Standby *unactivated* `IMFActivate` fallback paired with its target codec.
    standby_activate: Option<(VideoCodec, SendCom<IMFActivate>)>,
}

static HOST_CACHE_ACTIVE: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "host")]
static STANDBY_PRIME_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static SHARED_HW_CACHE: Mutex<SharedHwCache> = Mutex::new(SharedHwCache {
    standby_primed: None,
    standby_activate: None,
});

#[inline]
fn mf_subtype_for(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::H265 => MFVideoFormat_HEVC,
    }
}

fn take_or_enumerate_hw_encoder_activate(codec: VideoCodec) -> Result<IMFActivate, CodecError> {
    let cached = {
        let mut cache = SHARED_HW_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(&cache.standby_activate, Some((c, _)) if *c == codec) {
            cache.standby_activate.take().map(|(_, act)| act)
        } else {
            None
        }
    };
    if let Some(SendCom(activate)) = cached {
        return Ok(activate);
    }
    enumerate_hw_encoder_activate(codec)
}

fn return_standby_activate_if_empty(codec: VideoCodec, activate: IMFActivate) {
    if !HOST_CACHE_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let extra = {
        let mut cache = SHARED_HW_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if HOST_CACHE_ACTIVE.load(Ordering::Acquire) && cache.standby_activate.is_none() {
            cache.standby_activate = Some((codec, SendCom(activate)));
            None
        } else {
            Some(SendCom(activate))
        }
    };
    drop(extra);
}

fn has_healthy_standby_primed(codec: VideoCodec) -> bool {
    let cache = SHARED_HW_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache
        .standby_primed
        .as_ref()
        .is_some_and(|primed| primed.0.codec == codec)
}

fn take_standby_primed_encoder(
    codec: VideoCodec,
    width: u32,
    height: u32,
) -> Option<ActiveMfEncoder> {
    let (matched, discarded) = {
        let mut cache = SHARED_HW_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match cache.standby_primed.take() {
            Some(SendCom(primed))
                if primed.codec == codec && primed.width == width && primed.height == height =>
            {
                (Some(primed), None)
            }
            Some(other) => (None, Some(other)),
            None => (None, None),
        }
    };
    drop(discarded);
    matched
}

#[cfg(feature = "host")]
struct PrimeInFlightGuard;

#[cfg(feature = "host")]
impl Drop for PrimeInFlightGuard {
    fn drop(&mut self) {
        STANDBY_PRIME_IN_FLIGHT.store(false, Ordering::Release);
    }
}

#[cfg(feature = "host")]
fn primary_monitor_even_dims() -> (u32, u32) {
    let (raw_w, raw_h) = unsafe {
        (
            GetSystemMetrics(SM_CXSCREEN),
            GetSystemMetrics(SM_CYSCREEN),
        )
    };
    if raw_w >= 320 && raw_h >= 240 && raw_w <= 7680 && raw_h <= 4320 {
        let w = align_even(raw_w as u32);
        let h = align_even(raw_h as u32);
        if w >= 320 && h >= 240 {
            return (w, h);
        }
    }
    (1920, 1080)
}

#[cfg(feature = "host")]
fn prime_standby_mf_encoder(codec: VideoCodec) -> Result<(), CodecError> {
    let activate = take_or_enumerate_hw_encoder_activate(codec)?;
    let (width, height) = primary_monitor_even_dims();
    let started = Instant::now();
    let mut active = activate_mf_encoder(
        activate,
        MfEncoderParams {
            codec,
            width,
            height,
            bitrate_bps: STANDBY_PRIME_BITRATE_BPS,
            max_fps: STANDBY_PRIME_FPS,
            standby_prime: true,
        },
    )?;

    // Feed Frame #0 (black NV12 `Y=16, UV=128`) off the critical path to pay one-time VPU cold
    // initialization and capture parameter sets (`VPS+SPS+PPS` / `SPS+PPS`) into `param_injector`.
    // Only cache when Frame #0 emits a real non-empty keyframe cleanly (`!waiter_armed`) and, for
    // H.265, parameter sets were captured so subsequent forced IDRs stay self-contained.
    let y_len = (width as usize) * (height as usize);
    let uv_len = y_len / 2;
    let mut dummy_nv12 = vec![16u8; y_len + uv_len];
    dummy_nv12[y_len..].fill(128u8);
    let pkt = encode_nv12_into_active(&mut active, &dummy_nv12, false)?;
    let waiter_armed = active.event_waiter.as_ref().is_some_and(|w| w.armed);
    let has_params = active.param_injector.has_cached_param_sets();
    let valid_frame0 = pkt.as_ref().is_some_and(|p| p.keyframe)
        && active.emitted_any_output
        && !waiter_armed
        && (codec != VideoCodec::H265 || has_params);
    if !valid_frame0 {
        debug!(
            mft = %active.mft_name,
            codec = codec.label(),
            width,
            height,
            emitted = pkt.is_some(),
            keyframe = pkt.as_ref().is_some_and(|p| p.keyframe),
            frame0_bytes = pkt.as_ref().map_or(0, |p| p.data.len()),
            has_params,
            waiter_armed,
            "skipping standby MF encoder cache (driver buffered, missing keyframe, or missing param sets)"
        );
        return Ok(());
    }
    let frame0_bytes = pkt.as_ref().map_or(0, |p| p.data.len());
    let param_sets_bytes = active.param_injector.cached_param_sets_len();
    active.queued_outputs.clear();

    // Behavioral ForceKeyFrame check for hardware H.265 encoders (vendor-agnostic, off the
    // critical path): feed Frame #1 (changed mid-gray NV12) with `ForceKeyFrame = 1`.
    // Because Frame #0 already returned synchronously 1:1 (`!waiter_armed`), any compliant
    // 0-lag H.265 MFT must emit an IDR slice here. If it silently emits a non-IDR frame,
    // mark H.265 unreliable for this process so negotiation & standby immediately use H.264.
    if codec == VideoCodec::H265 {
        dummy_nv12[..y_len].fill(128u8);
        let probe_pkt = encode_nv12_into_active(&mut active, &dummy_nv12, true)?;
        let probe_waiter_armed = active.event_waiter.as_ref().is_some_and(|w| w.armed);
        active.queued_outputs.clear();
        match probe_pkt {
            Some(p1) if !p1.keyframe => {
                debug!(
                    mft = %active.mft_name,
                    codec = codec.label(),
                    frame1_bytes = p1.data.len(),
                    "standby MF H.265 encoder ignored CODECAPI_AVEncVideoForceKeyFrame"
                );
                crate::codec::mark_hw_h265_encoder_unreliable(
                    "hardware H.265 encoder ignored ForceKeyFrame during standby probe",
                );
                return Ok(());
            }
            Some(_) if !probe_waiter_armed => {}
            _ => {
                debug!(
                    mft = %active.mft_name,
                    codec = codec.label(),
                    probe_waiter_armed,
                    "skipping standby MF H.265 cache after buffered ForceKeyFrame probe"
                );
                return Ok(());
            }
        }
    }

    let mft_name = active.mft_name.clone();
    let provides_samples = active.provides_samples;
    let prime_ms = started.elapsed().as_millis() as u64;
    let extra = {
        let mut cache = SHARED_HW_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if HOST_CACHE_ACTIVE.load(Ordering::Acquire) && cache.standby_primed.is_none() {
            cache.standby_primed = Some(SendCom(active));
            None
        } else {
            Some(SendCom(active))
        }
    };
    let stored = extra.is_none();
    drop(extra);
    if stored {
        debug!(
            mft = %mft_name,
            codec = codec.label(),
            width,
            height,
            prime_ms,
            frame0_bytes,
            param_sets_bytes,
            provides_samples,
            "pre-primed standby Media Foundation HW encoder"
        );
    }
    Ok(())
}

/// Pre-warm a standby pre-primed HW encoder instance and fallback unactivated `IMFActivate`
/// while the host is idle.
#[cfg(feature = "host")]
pub(crate) fn prewarm_host_hw_cache(codec: VideoCodec) {
    HOST_CACHE_ACTIVE.store(true, Ordering::Release);
    replenish_host_hw_cache(codec);
}

/// Replenish the standby pre-primed HW encoder and fallback unactivated `IMFActivate` while the
/// host engine is active.
#[cfg(feature = "host")]
pub(crate) fn replenish_host_hw_cache(codec: VideoCodec) {
    if !HOST_CACHE_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    if let Err(e) = ensure_com_and_mf() {
        debug!(error = %e, "host HW cache prewarm skipped (MF unavailable)");
        return;
    }

    let (need_primed, stale_primed) = {
        let mut cache = SHARED_HW_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(primed) = &cache.standby_primed {
            if primed.0.codec == codec {
                (false, None)
            } else {
                (true, cache.standby_primed.take())
            }
        } else {
            (true, None)
        }
    };
    drop(stale_primed);

    if need_primed
        && HOST_CACHE_ACTIVE.load(Ordering::Acquire)
        && !STANDBY_PRIME_IN_FLIGHT.swap(true, Ordering::AcqRel)
    {
        let _prime_guard = PrimeInFlightGuard;
        if let Err(e) = prime_standby_mf_encoder(codec) {
            debug!(codec = codec.label(), error = %e, "standby MF HW encoder pre-priming skipped");
        }
    }

    // If standby behavioral verification just disqualified H.265, immediately pre-warm H.264 off
    // the critical path so the very first viewer session gets a hot pre-primed H.264 encoder.
    if codec == VideoCodec::H265 && crate::codec::is_hw_h265_encoder_marked_unreliable() {
        replenish_host_hw_cache(VideoCodec::H264);
        return;
    }

    let (need_activate, stale_activate) = {
        let mut cache = SHARED_HW_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &cache.standby_activate {
            Some((c, _)) if *c == codec => (false, None),
            Some(_) => (true, cache.standby_activate.take()),
            None => (true, None),
        }
    };
    drop(stale_activate);
    if need_activate && HOST_CACHE_ACTIVE.load(Ordering::Acquire) {
        match enumerate_hw_encoder_activate(codec) {
            Ok(activate) => {
                return_standby_activate_if_empty(codec, activate);
                debug!(
                    codec = codec.label(),
                    "prewarmed standby MF encoder probe"
                );
            }
            Err(e) => {
                debug!(codec = codec.label(), error = %e, "standby MF encoder probe unavailable");
            }
        }
    }
}

/// Release all cached host MFT handles immediately when the host stops (allows laptop dGPU
/// power-down and leaves zero stale handles across restarts).
#[cfg(feature = "host")]
pub(crate) fn clear_host_hw_cache() {
    HOST_CACHE_ACTIVE.store(false, Ordering::Release);
    let (old_primed, old_activate) = {
        let mut cache = SHARED_HW_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (cache.standby_primed.take(), cache.standby_activate.take())
    };
    drop(old_primed);
    drop(old_activate);
}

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
    static MF_STARTED: Mutex<bool> = Mutex::new(false);
    let mut started = MF_STARTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !*started {
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).map_err(|e| {
                CodecError::HardwareUnavailable(format!("MFStartup failed: {e}"))
            })?;
        }
        *started = true;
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

fn enumerate_hw_encoder_activate(codec: VideoCodec) -> Result<IMFActivate, CodecError> {
    // Explicitly require `MFT_ENUM_FLAG_HARDWARE` and NEVER filter by DXGI adapter VendorId
    // (drivers such as Glenfly Arise1020 expose PCI VEN_6766 on DXGI but legacy VEN_1106 on MFT).
    unsafe {
        let input_type = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output_type = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: mf_subtype_for(codec),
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
            return Err(CodecError::HardwareUnavailable(format!(
                "no hardware {} Media Foundation encoder found",
                codec.label()
            )));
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

struct MediaBufferUnlockGuard<'a>(&'a IMFMediaBuffer);

impl Drop for MediaBufferUnlockGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.Unlock();
        }
    }
}

struct Buffer2DUnlockGuard<'a>(&'a IMF2DBuffer);

impl Drop for Buffer2DUnlockGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            let _ = self.0.Unlock2D();
        }
    }
}

struct MappedTextureUnmapGuard<'a> {
    context: &'a ID3D11DeviceContext,
    tex: &'a ID3D11Texture2D,
}

impl Drop for MappedTextureUnmapGuard<'_> {
    fn drop(&mut self) {
        unsafe {
            self.context.Unmap(self.tex, 0);
        }
    }
}

struct ActivateShutdownGuard(Option<IMFActivate>);

impl ActivateShutdownGuard {
    fn disarm(mut self) -> IMFActivate {
        self.0
            .take()
            .expect("ActivateShutdownGuard disarmed more than once")
    }
}

impl Drop for ActivateShutdownGuard {
    fn drop(&mut self) {
        if let Some(activate) = self.0.take() {
            unsafe {
                let _ = activate.ShutdownObject();
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Nv12CropRect {
    offset_x: u32,
    offset_y: u32,
    width: u32,
    height: u32,
}

#[derive(Debug, Clone, Copy, Default)]
struct Nv12SurfaceLayout {
    width: u32,
    height: u32,
    stride: u32,
    crop: Nv12CropRect,
}

fn convert_cropped_nv12_planes(
    y: &[u8],
    uv: &[u8],
    pitch: u32,
    plane_dims: (u32, u32),
    crop: Nv12CropRect,
    uv_scratch: &mut Vec<u8>,
) -> Result<Option<BgraFrame>, CodecError> {
    let (plane_w, plane_h) = plane_dims;
    if plane_w == 0 || plane_h == 0 {
        return Ok(None);
    }
    if pitch < plane_w {
        return Err(CodecError::H264(format!(
            "invalid NV12 row pitch ({pitch} < surface width {plane_w})"
        )));
    }

    // Align aperture origin to even pixels for NV12 4:2:0 subsampling.
    let ox_aligned = align_even(crop.offset_x);
    let oy_aligned = align_even(crop.offset_y);
    let (ox, oy) = if ox_aligned < plane_w && oy_aligned < plane_h {
        (ox_aligned, oy_aligned)
    } else {
        (0, 0)
    };
    let max_w = plane_w - ox;
    let max_h = plane_h - oy;
    let w = align_even(if crop.width > 0 {
        crop.width.min(max_w)
    } else {
        max_w
    });
    let h = align_even(if crop.height > 0 {
        crop.height.min(max_h)
    } else {
        max_h
    });
    if w == 0 || h == 0 {
        return Ok(None);
    }

    let pitch_usize = pitch as usize;
    let y_off = (oy as usize)
        .checked_mul(pitch_usize)
        .and_then(|v| v.checked_add(ox as usize))
        .ok_or_else(|| CodecError::H264("NV12 Y aperture offset overflow".into()))?;
    let uv_off = ((oy as usize) / 2)
        .checked_mul(pitch_usize)
        .and_then(|v| v.checked_add(ox as usize))
        .ok_or_else(|| CodecError::H264("NV12 UV aperture offset overflow".into()))?;
    if y_off > y.len() || uv_off > uv.len() {
        return Err(CodecError::H264(format!(
            "NV12 aperture offset out of bounds (y_off={y_off}/{}, uv_off={uv_off}/{})",
            y.len(),
            uv.len()
        )));
    }

    nv12_to_bgra_with_scratch(&y[y_off..], pitch, &uv[uv_off..], pitch, w, h, uv_scratch).map(Some)
}

fn create_sample_from_bytes(
    bytes: &[u8],
    sample_time_hns: i64,
    duration_hns: i64,
) -> Result<IMFSample, CodecError> {
    let byte_len = u32::try_from(bytes.len())
        .map_err(|_| CodecError::H264("MF sample payload exceeds u32::MAX bytes".into()))?;
    unsafe {
        let sample = MFCreateSample()
            .map_err(|e| CodecError::H264(format!("MFCreateSample failed: {e}")))?;
        let buffer = MFCreateMemoryBuffer(byte_len)
            .map_err(|e| CodecError::H264(format!("MFCreateMemoryBuffer failed: {e}")))?;
        {
            let mut dst_ptr = std::ptr::null_mut();
            let mut max_len = 0u32;
            buffer
                .Lock(&mut dst_ptr, Some(&mut max_len), None)
                .map_err(|e| CodecError::H264(format!("IMFMediaBuffer::Lock failed: {e}")))?;
            let _unlock = MediaBufferUnlockGuard(&buffer);
            if !bytes.is_empty() {
                if dst_ptr.is_null() {
                    return Err(CodecError::H264(
                        "IMFMediaBuffer::Lock returned null pointer".into(),
                    ));
                }
                if (max_len as usize) < bytes.len() {
                    return Err(CodecError::H264(format!(
                        "IMFMediaBuffer capacity too small ({max_len} < {})",
                        bytes.len()
                    )));
                }
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst_ptr, bytes.len());
            }
        }
        buffer
            .SetCurrentLength(byte_len)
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
/// `IMF2DBuffer2` / `IMF2DBuffer` / contiguous buffer) to BGRA without losing frames when
/// `GetCurrentLength == 0`.
fn decode_nv12_sample_to_bgra(
    sample: &IMFSample,
    dxva: Option<&mut MfDecoderDxva>,
    layout: Nv12SurfaceLayout,
    uv_scratch: &mut Vec<u8>,
) -> Result<Option<BgraFrame>, CodecError> {
    let surface_width = layout.width;
    let surface_height = layout.height;
    let crop = layout.crop;
    let stride = layout.stride;
    if surface_width == 0 || surface_height == 0 {
        return Ok(None);
    }

    unsafe {
        // 1. Hardware DXVA path: `CMSH264DecoderMFT` with D3D manager outputs `IMFDXGIBuffer`
        // backed by a `D3D11_USAGE_DEFAULT` NV12 texture array; copy the decoded subresource
        // into a CPU-readable `D3D11_USAGE_STAGING` texture before mapping.
        if let Ok(first_buf) = sample.GetBufferByIndex(0) {
            if let Some(dxva) = dxva
                && let Ok(dxgi_buf) = first_buf.cast::<IMFDXGIBuffer>()
            {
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
                    if desc.Format != DXGI_FORMAT_NV12 {
                        return Err(CodecError::H264(format!(
                            "unexpected DXVA decoded texture format: {:?} (expected DXGI_FORMAT_NV12)",
                            desc.Format
                        )));
                    }
                    if desc.Width == 0 || desc.Height == 0 {
                        return Ok(None);
                    }
                    let fmt_raw = desc.Format.0 as u32;

                    let need_new = dxva.staging_cache.as_ref().is_none_or(|(_, sw, sh, sf)| {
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
                        dxva.device
                            .CreateTexture2D(&stg_desc, None, Some(&mut stg))
                            .map_err(|e| {
                                CodecError::H264(format!(
                                    "CreateTexture2D DXVA staging failed: {e}"
                                ))
                            })?;
                        let stg = stg.ok_or_else(|| {
                            CodecError::H264("null DXVA staging texture".into())
                        })?;
                        dxva.staging_cache = Some((stg, desc.Width, desc.Height, fmt_raw));
                    }

                    let (stg, stg_w, stg_h, _) = dxva
                        .staging_cache
                        .as_ref()
                        .ok_or_else(|| CodecError::H264("missing DXVA staging texture".into()))?;
                    dxva.context
                        .CopySubresourceRegion(stg, 0, 0, 0, 0, &src_tex, subresource, None);

                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    dxva.context
                        .Map(stg, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .map_err(|e| CodecError::H264(format!("DXVA staging Map failed: {e}")))?;
                    let _unmap = MappedTextureUnmapGuard {
                        context: &dxva.context,
                        tex: stg,
                    };

                    if mapped.pData.is_null() {
                        return Err(CodecError::H264(
                            "DXVA staging Map returned null pData".into(),
                        ));
                    }
                    let pitch = mapped.RowPitch;
                    if pitch < *stg_w {
                        return Err(CodecError::H264(format!(
                            "DXVA staging Map returned invalid RowPitch ({pitch} < width {})",
                            *stg_w
                        )));
                    }
                    let y_bytes = (pitch as usize)
                        .checked_mul(*stg_h as usize)
                        .ok_or_else(|| CodecError::H264("DXVA NV12 Y plane size overflow".into()))?;
                    let uv_bytes = (pitch as usize)
                        .checked_mul((*stg_h as usize) / 2)
                        .ok_or_else(|| CodecError::H264("DXVA NV12 UV plane size overflow".into()))?;
                    let total_bytes = y_bytes
                        .checked_add(uv_bytes)
                        .ok_or_else(|| CodecError::H264("DXVA NV12 total size overflow".into()))?;
                    let raw = std::slice::from_raw_parts(mapped.pData as *const u8, total_bytes);
                    let (y, uv) = raw.split_at(y_bytes);
                    return convert_cropped_nv12_planes(
                        y,
                        uv,
                        pitch,
                        (*stg_w, *stg_h),
                        crop,
                        uv_scratch,
                    );
                }
            }

            // 2a. Prefer `IMF2DBuffer2::Lock2DSize` so we get the authoritative backing buffer
            // bounds (`buf_start`, `buf_len`) alongside `scanline0` and `pitch`.
            if let Ok(buf_2d2) = first_buf.cast::<IMF2DBuffer2>() {
                let mut scanline0: *mut u8 = std::ptr::null_mut();
                let mut pitch_i32 = 0i32;
                let mut buf_start: *mut u8 = std::ptr::null_mut();
                let mut buf_len = 0u32;
                if buf_2d2
                    .Lock2DSize(
                        MF2DBuffer_LockFlags_Read,
                        &mut scanline0,
                        &mut pitch_i32,
                        &mut buf_start,
                        &mut buf_len,
                    )
                    .is_ok()
                {
                    let _unlock = Buffer2DUnlockGuard(&buf_2d2);
                    if !scanline0.is_null() && !buf_start.is_null() && pitch_i32 > 0 {
                        let pitch = pitch_i32 as u32;
                        if pitch >= surface_width
                            && let Some(y_bytes) =
                                (pitch as usize).checked_mul(surface_height as usize)
                            && let Some(uv_bytes) =
                                (pitch as usize).checked_mul((surface_height as usize) / 2)
                            && let Some(total_bytes) = y_bytes.checked_add(uv_bytes)
                            && (scanline0 as usize) >= (buf_start as usize)
                        {
                            let start_off = (scanline0 as usize) - (buf_start as usize);
                            if start_off
                                .checked_add(total_bytes)
                                .is_some_and(|end| end <= buf_len as usize)
                            {
                                let raw = std::slice::from_raw_parts(scanline0, total_bytes);
                                let (y, uv) = raw.split_at(y_bytes);
                                return convert_cropped_nv12_planes(
                                    y,
                                    uv,
                                    pitch,
                                    (surface_width, surface_height),
                                    crop,
                                    uv_scratch,
                                );
                            }
                        }
                    }
                    debug!(
                        null_ptr = scanline0.is_null() || buf_start.is_null(),
                        pitch = pitch_i32,
                        buf_len,
                        surface_width,
                        surface_height,
                        "IMF2DBuffer2::Lock2DSize bounds rejected; falling back to contiguous copy"
                    );
                }
            }

            // 2b. Legacy 2D system-memory buffer path (`IMF2DBuffer::Lock2D` succeeds even when
            // `GetCurrentLength()` is 0 and gives the authoritative row pitch).
            if let Ok(buf_2d) = first_buf.cast::<IMF2DBuffer>() {
                let mut scanline0: *mut u8 = std::ptr::null_mut();
                let mut pitch_i32 = 0i32;
                if buf_2d.Lock2D(&mut scanline0, &mut pitch_i32).is_ok() {
                    let _unlock = Buffer2DUnlockGuard(&buf_2d);
                    if !scanline0.is_null() && pitch_i32 > 0 {
                        let pitch = pitch_i32 as u32;
                        if pitch >= surface_width
                            && let Some(y_bytes) =
                                (pitch as usize).checked_mul(surface_height as usize)
                            && let Some(uv_bytes) =
                                (pitch as usize).checked_mul((surface_height as usize) / 2)
                            && let Some(total_bytes) = y_bytes.checked_add(uv_bytes)
                        {
                            let max_ok = match first_buf.GetMaxLength() {
                                Ok(max_len) if max_len > 0 => (max_len as usize) >= total_bytes,
                                _ => true,
                            };
                            let contig_min = (surface_width as usize)
                                .checked_mul(surface_height as usize)
                                .and_then(|y_min| {
                                    (surface_width as usize)
                                        .checked_mul((surface_height as usize) / 2)
                                        .and_then(|uv_min| y_min.checked_add(uv_min))
                                });
                            let contig_ok = match (buf_2d.GetContiguousLength(), contig_min) {
                                (Ok(clen), Some(min_req)) if clen > 0 => {
                                    (clen as usize) >= min_req
                                }
                                _ => true,
                            };
                            if max_ok && contig_ok {
                                let raw = std::slice::from_raw_parts(scanline0, total_bytes);
                                let (y, uv) = raw.split_at(y_bytes);
                                return convert_cropped_nv12_planes(
                                    y,
                                    uv,
                                    pitch,
                                    (surface_width, surface_height),
                                    crop,
                                    uv_scratch,
                                );
                            }
                        }
                    }
                    debug!(
                        null_ptr = scanline0.is_null(),
                        pitch = pitch_i32,
                        surface_width,
                        surface_height,
                        "IMF2DBuffer::Lock2D bounds rejected; falling back to contiguous copy"
                    );
                }
            }
        }

        // 3. Contiguous memory buffer fallback.
        let buffer = sample
            .ConvertToContiguousBuffer()
            .map_err(|e| CodecError::H264(format!("ConvertToContiguousBuffer failed: {e}")))?;
        let mut ptr = std::ptr::null_mut();
        let mut max_len = 0u32;
        let mut cur_len = 0u32;
        buffer
            .Lock(&mut ptr, Some(&mut max_len), Some(&mut cur_len))
            .map_err(|e| CodecError::H264(format!("output buffer Lock failed: {e}")))?;
        let _unlock = MediaBufferUnlockGuard(&buffer);

        if ptr.is_null() || cur_len == 0 {
            return Ok(None);
        }
        if max_len > 0 && cur_len > max_len {
            return Err(CodecError::H264(format!(
                "MF contiguous buffer cur_len ({cur_len}) exceeds max_len ({max_len})"
            )));
        }

        let stride = stride.max(surface_width);
        let y_bytes = (stride as usize)
            .checked_mul(surface_height as usize)
            .ok_or_else(|| CodecError::H264("MF NV12 Y plane size overflow".into()))?;
        let uv_bytes = (stride as usize)
            .checked_mul((surface_height as usize) / 2)
            .ok_or_else(|| CodecError::H264("MF NV12 UV plane size overflow".into()))?;
        let total_bytes = y_bytes
            .checked_add(uv_bytes)
            .ok_or_else(|| CodecError::H264("MF NV12 total size overflow".into()))?;
        if (cur_len as usize) < total_bytes {
            return Ok(None);
        }
        let raw = std::slice::from_raw_parts(ptr, cur_len as usize);
        let (y, uv) = raw.split_at(y_bytes);
        convert_cropped_nv12_planes(
            y,
            &uv[..uv_bytes],
            stride,
            (surface_width, surface_height),
            crop,
            uv_scratch,
        )
    }
}

fn copy_sample_bytes(sample: &IMFSample) -> Result<Vec<u8>, CodecError> {
    unsafe {
        let buffer = sample
            .ConvertToContiguousBuffer()
            .map_err(|e| CodecError::H264(format!("ConvertToContiguousBuffer failed: {e}")))?;
        let mut ptr = std::ptr::null_mut();
        let mut max_len = 0u32;
        let mut cur_len = 0u32;
        buffer
            .Lock(&mut ptr, Some(&mut max_len), Some(&mut cur_len))
            .map_err(|e| CodecError::H264(format!("output buffer Lock failed: {e}")))?;
        let _unlock = MediaBufferUnlockGuard(&buffer);
        if cur_len == 0 {
            return Ok(Vec::new());
        }
        if ptr.is_null() {
            return Err(CodecError::H264(
                "output buffer Lock returned null pointer with non-zero length".into(),
            ));
        }
        if max_len > 0 && cur_len > max_len {
            return Err(CodecError::H264(format!(
                "output buffer cur_len ({cur_len}) exceeds max_len ({max_len})"
            )));
        }
        Ok(std::slice::from_raw_parts(ptr, cur_len as usize).to_vec())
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

fn read_mft_friendly_name(activate: &IMFActivate) -> Option<String> {
    unsafe {
        let mut raw = PWSTR::null();
        let mut len = 0u32;
        activate
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut raw, &mut len)
            .ok()?;
        let name = if !raw.0.is_null() && len > 0 {
            let slice = std::slice::from_raw_parts(raw.0, len as usize);
            Some(String::from_utf16_lossy(slice))
        } else {
            None
        };
        if !raw.0.is_null() {
            CoTaskMemFree(Some(raw.0.cast()));
        }
        name
    }
}

fn apply_mf_bitrate(codec_api: &ICodecAPI, prev_bps: u32, bitrate_bps: u32, is_cbr: bool) {
    // Under CBR, keep peak ceiling strictly equal to target bitrate and use a tight VBV buffer
    // (~0.25s, capped at 128 KB) so initial IDRs and low-fps frames never explode to 300-450 KB
    // or overshoot Smooth (1.5 Mbps) targets into WSS relay bufferbloat.
    let (max_bps, vbv_bytes) = if is_cbr {
        (
            bitrate_bps,
            (bitrate_bps / 32).clamp(32 * 1024, 128 * 1024),
        )
    } else {
        (
            bitrate_bps.saturating_mul(5) / 4,
            (bitrate_bps / 24).clamp(48 * 1024, 192 * 1024),
        )
    };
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

struct ActiveMfEncoder {
    // Drop MFT interfaces and reusable output sample BEFORE shutting down `activate`.
    event_waiter: Option<MfAsyncEventWaiter>,
    codec_api: Option<ICodecAPI>,
    output_sample: Option<IMFSample>,
    transform: IMFTransform,
    activate: IMFActivate,
    codec: VideoCodec,
    mft_name: String,
    provides_samples: bool,
    output_buf_size: u32,
    width: u32,
    height: u32,
    bitrate_bps: u32,
    is_cbr: bool,
    emitted_any_output: bool,
    pts: WallClockPtsTracker,
    param_injector: AnnexBParamSetInjector,
    /// Unfulfilled `METransformNeedInput` credits emitted by async HW MFTs (must be honored 1:1
    /// with `ProcessInput` to avoid deadlocking `BeginGetEvent`).
    pending_need_input: usize,
    /// FIFO queue of drained encoded packets so multiple `METransformHaveOutput` events before
    /// `METransformNeedInput` never overwrite or drop earlier encoded packets.
    queued_outputs: VecDeque<EncodedPacket>,
}

impl Drop for ActiveMfEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.activate.ShutdownObject();
        }
    }
}

struct MfEncoderParams {
    codec: VideoCodec,
    width: u32,
    height: u32,
    bitrate_bps: u32,
    max_fps: f32,
    standby_prime: bool,
}

fn activate_mf_encoder(
    activate: IMFActivate,
    params: MfEncoderParams,
) -> Result<ActiveMfEncoder, CodecError> {
    let MfEncoderParams {
        codec,
        width,
        height,
        bitrate_bps,
        max_fps,
        standby_prime,
    } = params;
    unsafe {
        let mft_name = read_mft_friendly_name(&activate)
            .unwrap_or_else(|| format!("unknown-hw-{}", codec.label()));
        let transform: IMFTransform = activate.ActivateObject().map_err(|e| {
            CodecError::H264(format!("ActivateObject {} MFT failed: {e}", codec.label()))
        })?;
        // Guarantee `IMFActivate::ShutdownObject()` runs if setup fails before `ActiveMfEncoder`
        // takes ownership.
        let activate_guard = ActivateShutdownGuard(Some(activate));

        let mut is_async = false;
        if let Ok(attrs) = transform.GetAttributes() {
            if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                is_async = true;
                let _ = attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1);
            }
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        }

        // NOTE: Do NOT send `MFT_MESSAGE_SET_D3D_MANAGER` when feeding CPU `MFCreateMemoryBuffer`
        // NV12 samples. Hardware MFTs selected via `MFT_ENUM_FLAG_HARDWARE` (NVENC / QSV / AMF /
        // Glenfly) run on GPU without a D3D manager in system-memory mode (matching FFmpeg
        // `mfenc.c`), whereas binding a D3D manager with CPU buffers breaks D3D11-aware encoders
        // such as `Glenfly MFT H.265` (causing 6-byte empty NAL stubs).

        let fps = (max_fps.round() as u32).clamp(1, 120);
        // Remote desktop runs on reliable TCP/WSS, so avoid 2-second periodic IDR spikes
        // (which cause breathing blur and relay queue bursts); rely on explicit `force_idr`.
        let long_gop = (fps * 60).clamp(600, 3600);
        let codec_api: Option<ICodecAPI> = transform.cast().ok();
        let mut rc_label = "default";
        let mut is_cbr = false;
        if let Some(api) = &codec_api {
            let _ = set_codec_u32(
                api,
                &CODECAPI_AVScenarioInfo,
                "ScenarioInfo(DisplayRemoting)",
                eAVScenarioInfo_DisplayRemoting.0 as u32,
            );
            let _ = set_codec_bool(api, &CODECAPI_AVLowLatencyMode, "LowLatencyMode", true);
            // Prefer CBR (matching RustDesk) so hardware rate control honors runtime bitrate
            // changes tightly and avoids 300-450 KB VBR IDR spikes on WSS relay links.
            if set_codec_u32(
                api,
                &CODECAPI_AVEncCommonRateControlMode,
                "RateControlMode(CBR)",
                eAVEncCommonRateControlMode_CBR.0 as u32,
            ) {
                rc_label = "CBR";
                is_cbr = true;
            } else if set_codec_u32(
                api,
                &CODECAPI_AVEncCommonRateControlMode,
                "RateControlMode(PeakConstrainedVBR)",
                eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32,
            ) {
                rc_label = "PeakConstrainedVBR";
            }
            apply_mf_bitrate(api, 0, bitrate_bps, is_cbr);
            let _ = set_codec_u32(api, &CODECAPI_AVEncMPVGOPSize, "GOPSize", long_gop);
            // Keep B-frames disabled so Main/High Profile adds zero reordering delay.
            let _ = set_codec_u32(
                api,
                &CODECAPI_AVEncMPVDefaultBPictureCount,
                "DefaultBPictureCount",
                0,
            );
            if codec == VideoCodec::H264 {
                let _ = set_codec_bool(api, &CODECAPI_AVEncH264CABACEnable, "H264CABAC", true);
            }
            // Favor low-latency speed/quality balance (33 vs 70) so QSV/AMF/NVENC/Glenfly avoid
            // slow lookahead presets and heavy first-frame pipeline init.
            let _ = set_codec_u32(
                api,
                &CODECAPI_AVEncCommonQualityVsSpeed,
                "QualityVsSpeed",
                33,
            );
            // Only set `MinQP` when appropriate for the codec (H.264 only). Omitting `MinQP` on
            // H.265 prevents drivers like Glenfly MFT H.265 from turning CBR into near-CQP 30+ Mbps
            // bursts during scrolling while preserving strict `MeanBitRate` tracking.
            if let Some(min_qp) = mf_encoder_min_qp(codec) {
                let _ = set_codec_u32(api, &CODECAPI_AVEncVideoMinQP, "MinQP", min_qp);
            }
        }

        // Media Foundation encoders require configuring OUTPUT type BEFORE INPUT type.
        // Always include `eAVEncH265VProfile_Main_420_8` for H.265 (required by Glenfly H.265 MFT).
        let subtype = mf_subtype_for(codec);
        let profile_candidates: &[(&str, Option<u32>)] = match codec {
            VideoCodec::H264 => &[
                ("High", Some(eAVEncH264VProfile_High.0 as u32)),
                ("Main", Some(eAVEncH264VProfile_Main.0 as u32)),
                ("Base", Some(eAVEncH264VProfile_Base.0 as u32)),
            ],
            VideoCodec::H265 => &[
                ("Main", Some(eAVEncH265VProfile_Main_420_8.0 as u32)),
                ("default", None),
            ],
        };
        let mut selected_profile = "default";
        let mut last_out_err = None;
        for &(profile_name, profile_val) in profile_candidates {
            let out_type = MFCreateMediaType()
                .map_err(|e| CodecError::H264(format!("MFCreateMediaType output failed: {e}")))?;
            out_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| CodecError::H264(e.to_string()))?;
            out_type
                .SetGUID(&MF_MT_SUBTYPE, &subtype)
                .map_err(|e| CodecError::H264(e.to_string()))?;
            out_type
                .SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)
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
            if let Some(pval) = profile_val {
                let _ = out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, pval);
            }
            match transform.SetOutputType(0, &out_type, 0) {
                Ok(()) => {
                    selected_profile = profile_name;
                    last_out_err = None;
                    break;
                }
                Err(e) => {
                    debug!(
                        codec = codec.label(),
                        profile = profile_name,
                        error = %e,
                        "MF SetOutputType rejected profile; trying fallback"
                    );
                    last_out_err = Some(e);
                }
            }
        }
        if let Some(e) = last_out_err {
            return Err(CodecError::H264(format!(
                "SetOutputType {} failed: {e}",
                codec.label()
            )));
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
        let _ = in_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, width);
        if let Some(sample_bytes) = width
            .checked_mul(height)
            .and_then(|px| px.checked_mul(3))
            .map(|n| n / 2)
        {
            let _ = in_type.SetUINT32(&MF_MT_SAMPLE_SIZE, sample_bytes);
        }
        transform
            .SetInputType(0, &in_type, 0)
            .map_err(|e| CodecError::H264(format!("SetInputType NV12 failed: {e}")))?;

        // Re-assert bitrate/GOP (and H.264 MinQP) after media type negotiation because some Intel
        // QSV / AMD AMF MFTs reset ICodecAPI rate-control targets when SetOutputType/SetInputType
        // runs.
        if let Some(api) = &codec_api {
            apply_mf_bitrate(api, 0, bitrate_bps, is_cbr);
            let _ = set_codec_u32(api, &CODECAPI_AVEncMPVGOPSize, "GOPSize", long_gop);
            if let Some(min_qp) = mf_encoder_min_qp(codec) {
                let _ = set_codec_u32(api, &CODECAPI_AVEncVideoMinQP, "MinQP", min_qp);
            }
        }

        let out_info = transform
            .GetOutputStreamInfo(0)
            .map_err(|e| CodecError::H264(format!("GetOutputStreamInfo failed: {e}")))?;
        let provides_samples = (out_info.dwFlags
            & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
            != 0;
        let output_buf_size = recommended_mf_output_buf_size(out_info.cbSize, width, height);

        transform
            .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
            .map_err(|e| CodecError::H264(format!("BEGIN_STREAMING failed: {e}")))?;
        transform
            .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            .map_err(|e| CodecError::H264(format!("START_OF_STREAM failed: {e}")))?;

        let event_waiter = if is_async {
            let ev_gen: IMFMediaEventGenerator = transform.cast().map_err(|e| {
                CodecError::H264(format!("async MFT missing IMFMediaEventGenerator: {e}"))
            })?;
            Some(MfAsyncEventWaiter::new(ev_gen))
        } else {
            None
        };

        if standby_prime {
            debug!(
                mft = %mft_name,
                codec = codec.label(),
                width,
                height,
                is_async,
                provides_samples,
                output_buf_size,
                profile = selected_profile,
                rc = rc_label,
                bitrate_bps,
                min_qp = ?mf_encoder_min_qp(codec),
                gop = long_gop,
                "Media Foundation HW encoder activated for standby priming"
            );
        } else {
            info!(
                mft = %mft_name,
                codec = codec.label(),
                width,
                height,
                is_async,
                provides_samples,
                output_buf_size,
                profile = selected_profile,
                rc = rc_label,
                bitrate_bps,
                min_qp = ?mf_encoder_min_qp(codec),
                gop = long_gop,
                "Media Foundation HW encoder ready"
            );
        }
        Ok(ActiveMfEncoder {
            event_waiter,
            codec_api,
            output_sample: None,
            transform,
            activate: activate_guard.disarm(),
            codec,
            mft_name,
            provides_samples,
            output_buf_size,
            width,
            height,
            bitrate_bps,
            is_cbr,
            emitted_any_output: false,
            pts: WallClockPtsTracker::new(max_fps),
            param_injector: AnnexBParamSetInjector::default(),
            pending_need_input: 0,
            queued_outputs: VecDeque::new(),
        })
    }
}

fn encode_nv12_into_active(
    active: &mut ActiveMfEncoder,
    nv12_buf: &[u8],
    force_idr: bool,
) -> Result<Option<EncodedPacket>, CodecError> {
    let (sample_time, duration_hns) = active.pts.next_sample_timing(Instant::now());

    // Frame #0 of a freshly activated encoder is always a natural IDR; only request explicit
    // `CODECAPI_AVEncVideoForceKeyFrame` once the encoder has already emitted output (including
    // when reusing a pre-primed standby encoder).
    let effective_force_idr = force_idr && active.emitted_any_output;
    if effective_force_idr
        && let Some(api) = &active.codec_api
    {
        let _ = set_codec_u32(
            api,
            &CODECAPI_AVEncVideoForceKeyFrame,
            "ForceKeyFrame",
            1,
        );
    }

    let input_sample = create_sample_from_bytes(nv12_buf, sample_time, duration_hns)?;

    unsafe {
        if let Some(waiter) = active.event_waiter.as_mut() {
            // Async hardware MFT: honor every `METransformNeedInput` 1:1 with `ProcessInput`,
            // wait via event-driven `BeginGetEvent` + `Condvar::wait_timeout` (zero sleep
            // oversleep + bounded timeout), and buffer outputs in FIFO `queued_outputs`.
            let mut fed = false;
            if active.pending_need_input > 0 {
                active.pending_need_input -= 1;
                match active.transform.ProcessInput(0, &input_sample, 0) {
                    Ok(()) => {
                        fed = true;
                        if let Some(pkt) = active.queued_outputs.pop_front() {
                            return Ok(Some(pkt));
                        }
                    }
                    Err(e) if e.code() == MF_E_NOTACCEPTING => {
                        debug!("async MF encoder returned MF_E_NOTACCEPTING; draining events");
                    }
                    Err(e) => {
                        return Err(CodecError::H264(format!("MFT ProcessInput failed: {e}")));
                    }
                }
            }

            let wait_started = Instant::now();
            let wait_timeout = if active.emitted_any_output {
                ASYNC_MFT_EVENT_TIMEOUT
            } else {
                ASYNC_MFT_FIRST_FRAME_TIMEOUT
            };
            let deadline = wait_started + wait_timeout;
            let mut handled_events = 0usize;

            while handled_events < MAX_ASYNC_MFT_EVENTS_PER_CALL {
                let Some(ev) = waiter.next_event(deadline)? else {
                    debug!(
                        elapsed_ms = wait_started.elapsed().as_millis() as u64,
                        fed,
                        handled_events,
                        queued_outputs = active.queued_outputs.len(),
                        "async MF encoder event wait timed out"
                    );
                    if fed {
                        return Ok(active.queued_outputs.pop_front());
                    }
                    return Err(CodecError::H264(
                        "async MF encoder timed out waiting for METransformNeedInput".into(),
                    ));
                };

                handled_events += 1;
                let ev_type = ev.GetType().map_err(|e| {
                    CodecError::H264(format!("IMFMediaEvent::GetType failed: {e}"))
                })?;
                if ev_type == METransformNeedInput.0 as u32 {
                    if !fed {
                        active
                            .transform
                            .ProcessInput(0, &input_sample, 0)
                            .map_err(|e| {
                                CodecError::H264(format!("MFT ProcessInput failed: {e}"))
                            })?;
                        fed = true;
                        if let Some(pkt) = active.queued_outputs.pop_front() {
                            return Ok(Some(pkt));
                        }
                    } else {
                        // MFT wants another input frame before emitting output; credit it and
                        // return any already-queued output without deadlocking.
                        active.pending_need_input += 1;
                        return Ok(active.queued_outputs.pop_front());
                    }
                } else if ev_type == METransformHaveOutput.0 as u32 {
                    let mut out_ctx = MfOutputContext {
                        transform: &active.transform,
                        codec: active.codec,
                        mft_name: &active.mft_name,
                        provides_samples: active.provides_samples,
                        output_buf_size: &mut active.output_buf_size,
                        output_sample: &mut active.output_sample,
                        param_injector: &mut active.param_injector,
                        width: active.width,
                        height: active.height,
                    };
                    if let Some(pkt) = pull_encoded_output(&mut out_ctx)? {
                        active.emitted_any_output = true;
                        active.queued_outputs.push_back(pkt);
                        if fed {
                            return Ok(active.queued_outputs.pop_front());
                        }
                    }
                } else if ev_type == MEError.0 as u32 {
                    let hr = ev.GetStatus().unwrap_or(HRESULT(0));
                    return Err(CodecError::H264(format!(
                        "async MF encoder emitted MEError ({hr:?})"
                    )));
                }
            }
            if !fed {
                return Err(CodecError::H264(
                    "async MF encoder exceeded event limit without accepting input".into(),
                ));
            }
            Ok(active.queued_outputs.pop_front())
        } else {
            // Synchronous MFT: drain output on `MF_E_NOTACCEPTING` rather than dropping input.
            let mut fed = false;
            for _ in 0..4 {
                match active.transform.ProcessInput(0, &input_sample, 0) {
                    Ok(()) => {
                        fed = true;
                        break;
                    }
                    Err(e) if e.code() == MF_E_NOTACCEPTING => {
                        let mut out_ctx = MfOutputContext {
                            transform: &active.transform,
                            codec: active.codec,
                            mft_name: &active.mft_name,
                            provides_samples: active.provides_samples,
                            output_buf_size: &mut active.output_buf_size,
                            output_sample: &mut active.output_sample,
                            param_injector: &mut active.param_injector,
                            width: active.width,
                            height: active.height,
                        };
                        if let Some(pkt) = pull_encoded_output(&mut out_ctx)? {
                            active.emitted_any_output = true;
                            active.queued_outputs.push_back(pkt);
                        }
                    }
                    Err(e) => {
                        return Err(CodecError::H264(format!(
                            "sync MFT ProcessInput failed: {e}"
                        )));
                    }
                }
            }
            if !fed {
                return Err(CodecError::H264(
                    "sync MF encoder remained MF_E_NOTACCEPTING after draining output".into(),
                ));
            }
            let mut out_ctx = MfOutputContext {
                transform: &active.transform,
                codec: active.codec,
                mft_name: &active.mft_name,
                provides_samples: active.provides_samples,
                output_buf_size: &mut active.output_buf_size,
                output_sample: &mut active.output_sample,
                param_injector: &mut active.param_injector,
                width: active.width,
                height: active.height,
            };
            if let Some(pkt) = pull_encoded_output(&mut out_ctx)? {
                active.emitted_any_output = true;
                active.queued_outputs.push_back(pkt);
            }
            Ok(active.queued_outputs.pop_front())
        }
    }
}

/// Hardware H.264 / H.265 encoder backed by Windows Media Foundation (NVENC / QSV / AMF / Glenfly).
pub struct MfH264Encoder {
    codec: VideoCodec,
    cfg: EncoderConfig,
    /// Retained unactivated MFT from `new()` so first activation avoids repeating `MFTEnumEx`.
    probed_activate: Option<IMFActivate>,
    active: Option<ActiveMfEncoder>,
    last_frame: Vec<u8>,
    tight_bgra: Vec<u8>,
    nv12_buf: Vec<u8>,
    nv12_valid: bool,
}

pub(crate) fn supports_hw_h265_encoder() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        ensure_com_and_mf().is_ok() && enumerate_hw_encoder_activate(VideoCodec::H265).is_ok()
    })
}

pub(crate) fn supports_hw_h265_decoder() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| MfH264Decoder::new_for(VideoCodec::H265).is_ok())
}

impl MfH264Encoder {
    pub fn new(cfg: EncoderConfig) -> Result<Self, CodecError> {
        Self::new_for(VideoCodec::H264, cfg)
    }

    pub fn new_for(codec: VideoCodec, cfg: EncoderConfig) -> Result<Self, CodecError> {
        ensure_com_and_mf()?;
        if has_healthy_standby_primed(codec) {
            info!(
                codec = codec.label(),
                "detected Windows Media Foundation hardware encoder (pre-primed standby ready)"
            );
            return Ok(Self {
                codec,
                cfg,
                probed_activate: None,
                active: None,
                last_frame: Vec::new(),
                tight_bgra: Vec::new(),
                nv12_buf: Vec::new(),
                nv12_valid: false,
            });
        }
        // Reuse the host's standby unactivated `IMFActivate` when available, avoiding redundant
        // MFT enumeration on every session.
        let activate = take_or_enumerate_hw_encoder_activate(codec)?;
        info!(
            codec = codec.label(),
            "detected Windows Media Foundation hardware encoder"
        );
        Ok(Self {
            codec,
            cfg,
            probed_activate: Some(activate),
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

        if self.active.is_none()
            && let Some(mut primed) = take_standby_primed_encoder(self.codec, width, height)
        {
            if let Some(activate) = self.probed_activate.take() {
                return_standby_activate_if_empty(self.codec, activate);
            }
            primed.pts.retarget_fps(self.cfg.max_fps);
            if primed.bitrate_bps != self.cfg.bitrate_bps {
                if let Some(api) = &primed.codec_api {
                    apply_mf_bitrate(
                        api,
                        primed.bitrate_bps,
                        self.cfg.bitrate_bps,
                        primed.is_cbr,
                    );
                }
                primed.bitrate_bps = self.cfg.bitrate_bps;
            }
            info!(
                mft = %primed.mft_name,
                codec = primed.codec.label(),
                width,
                height,
                is_async = primed.event_waiter.is_some(),
                provides_samples = primed.provides_samples,
                param_sets_bytes = primed.param_injector.cached_param_sets_len(),
                rc = if primed.is_cbr { "CBR" } else { "VBR" },
                bitrate_bps = primed.bitrate_bps,
                min_qp = ?mf_encoder_min_qp(primed.codec),
                "reused pre-primed Media Foundation HW encoder"
            );
            self.last_frame.clear();
            self.nv12_valid = false;
            self.active = Some(primed);
            return Ok(());
        }

        // Explicitly drop any previous active encoder BEFORE activating a replacement MFT so
        // `IMFActivate::ShutdownObject()` releases the old NVENC/QSV/AMF/Glenfly HW session first.
        drop(self.active.take());
        let activate = match self.probed_activate.take() {
            Some(act) => act,
            None => take_or_enumerate_hw_encoder_activate(self.codec)?,
        };

        let active = activate_mf_encoder(
            activate,
            MfEncoderParams {
                codec: self.codec,
                width,
                height,
                bitrate_bps: self.cfg.bitrate_bps,
                max_fps: self.cfg.max_fps,
                standby_prime: false,
            },
        )?;
        self.last_frame.clear();
        self.nv12_valid = false;
        self.active = Some(active);
        Ok(())
    }

    fn encode_current_nv12(&mut self, force_idr: bool) -> Result<Option<EncodedPacket>, CodecError> {
        let active = self
            .active
            .as_mut()
            .ok_or_else(|| CodecError::H264("MF encoder missing".into()))?;
        encode_nv12_into_active(active, &self.nv12_buf, force_idr)
    }
}

impl VideoEncoder for MfH264Encoder {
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
                return Ok(self
                    .active
                    .as_mut()
                    .and_then(|a| a.queued_outputs.pop_front()));
            }
        }

        bgra_to_nv12_packed(bgra_slice, row_bytes, w, h, &mut self.nv12_buf)?;
        self.nv12_valid = true;

        self.encode_current_nv12(force_idr || resolution_changed)
    }

    fn encode_repeat(&mut self, frame: &BgraFrame) -> Result<Option<EncodedPacket>, CodecError> {
        let w = align_even(frame.width);
        let h = align_even(frame.height);
        if let Some(active) = self.active.as_mut()
            && active.width == w
            && active.height == h
            && let Some(pkt) = active.queued_outputs.pop_front()
        {
            return Ok(Some(pkt));
        }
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
        if let Some(active) = self.active.as_mut() {
            if let Some(api) = &active.codec_api {
                apply_mf_bitrate(api, prev_bps, bitrate_bps, active.is_cbr);
            }
            active.bitrate_bps = bitrate_bps;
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
            .is_some_and(|a| a.event_waiter.is_some())
    }
}

const MAX_MF_OUTPUT_BUF_SIZE: u32 = 16 * 1024 * 1024;

struct MfOutputContext<'a> {
    transform: &'a IMFTransform,
    codec: VideoCodec,
    mft_name: &'a str,
    provides_samples: bool,
    output_buf_size: &'a mut u32,
    output_sample: &'a mut Option<IMFSample>,
    param_injector: &'a mut AnnexBParamSetInjector,
    width: u32,
    height: u32,
}

unsafe fn prepare_reusable_output_sample(
    slot: &mut Option<IMFSample>,
    min_bytes: u32,
) -> Result<IMFSample, CodecError> {
    if let Some(existing) = slot.take()
        && let Ok(buf) = unsafe { existing.GetBufferByIndex(0) }
        && unsafe { buf.GetMaxLength() }.is_ok_and(|cap| cap >= min_bytes)
        && unsafe { buf.SetCurrentLength(0) }.is_ok()
    {
        // Clear stale attributes (such as `MFSampleExtension_CleanPoint`) left over from a
        // previous frame before handing the sample back to `ProcessOutput`.
        let _ = unsafe { existing.DeleteAllItems() };
        return Ok(existing);
    }
    let s = unsafe { MFCreateSample() }
        .map_err(|e| CodecError::H264(format!("MFCreateSample out failed: {e}")))?;
    let b = unsafe { MFCreateMemoryBuffer(min_bytes) }
        .map_err(|e| CodecError::H264(format!("MFCreateMemoryBuffer out failed: {e}")))?;
    unsafe { s.AddBuffer(&b) }
        .map_err(|e| CodecError::H264(format!("AddBuffer out failed: {e}")))?;
    Ok(s)
}

unsafe fn pull_encoded_output(
    ctx: &mut MfOutputContext<'_>,
) -> Result<Option<EncodedPacket>, CodecError> {
    for _ in 0..4 {
        let pre_sample = if ctx.provides_samples {
            None
        } else {
            Some(unsafe {
                prepare_reusable_output_sample(ctx.output_sample, *ctx.output_buf_size)
            }?)
        };

        let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(pre_sample),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        }];
        let mut status = 0u32;

        let res = unsafe { ctx.transform.ProcessOutput(0, &mut out_buf, &mut status) };
        let [out] = out_buf;
        let sample_opt = ManuallyDrop::into_inner(out.pSample);
        let _events_opt = ManuallyDrop::into_inner(out.pEvents);

        match res {
            Ok(()) => {
                let Some(sample) = sample_opt else {
                    return Ok(None);
                };
                let clean_point =
                    unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
                let raw_data = copy_sample_bytes(&sample)?;
                if !ctx.provides_samples {
                    *ctx.output_sample = Some(sample);
                }
                if raw_data.is_empty() {
                    return Ok(None);
                }
                let (data, keyframe, summary) =
                    ctx.param_injector
                        .process_packet(ctx.codec, clean_point, raw_data);
                if !summary.has_vcl_slice {
                    debug!(
                        mft = %ctx.mft_name,
                        codec = ctx.codec.label(),
                        bytes = data.len(),
                        has_param_sets = summary.has_param_sets,
                        "ignoring non-VCL or empty MF encoder output sample"
                    );
                    return Ok(None);
                }
                return Ok(Some(EncodedPacket {
                    codec: ctx.codec,
                    width: ctx.width,
                    height: ctx.height,
                    keyframe,
                    data: Bytes::from(data),
                }));
            }
            Err(e)
                if e.code() == MF_E_BUFFERTOOSMALL
                    && !ctx.provides_samples
                    && *ctx.output_buf_size < MAX_MF_OUTPUT_BUF_SIZE =>
            {
                *ctx.output_buf_size = (*ctx.output_buf_size)
                    .saturating_mul(2)
                    .min(MAX_MF_OUTPUT_BUF_SIZE);
                *ctx.output_sample = None;
                debug!(
                    mft = %ctx.mft_name,
                    codec = ctx.codec.label(),
                    next_buf_size = *ctx.output_buf_size,
                    "MF encoder output buffer too small; resizing and retrying ProcessOutput"
                );
            }
            Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                if !ctx.provides_samples {
                    *ctx.output_sample = sample_opt;
                }
                return Ok(None);
            }
            Err(e) => {
                return Err(CodecError::H264(format!("MFT ProcessOutput failed: {e}")));
            }
        }
    }
    Err(CodecError::H264(format!(
        "MFT ProcessOutput exceeded max output buffer size ({MAX_MF_OUTPUT_BUF_SIZE} bytes)"
    )))
}

struct MfDecoderDxva {
    // Drop staging texture BEFORE releasing D3D11 device/context/manager.
    staging_cache: Option<(ID3D11Texture2D, u32, u32, u32)>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    _manager: IMFDXGIDeviceManager,
}

/// Video decoder backed by Windows Media Foundation (`CMSH264DecoderMFT` / `CLSID_MSH265DecoderMFT`),
/// supporting both DXVA hardware decoding and pure-CPU software H.264 decoding (including High Profile).
pub struct MfH264Decoder {
    // Drop MFT transform BEFORE releasing any attached DXVA D3D11 resources.
    transform: IMFTransform,
    dxva: Option<MfDecoderDxva>,
    provides_samples: bool,
    output_buf_size: u32,
    width: u32,
    height: u32,
    display_offset_x: u32,
    display_offset_y: u32,
    display_width: u32,
    display_height: u32,
    stride: u32,
    sample_index: i64,
    /// Reusable tightly-packed UV scratch buffer for strided NV12 surfaces (avoids per-frame 1MB alloc).
    uv_scratch: Vec<u8>,
}

impl Drop for MfH264Decoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if self.dxva.is_some() {
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
            }
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
        }
    }
}

impl MfH264Decoder {
    pub fn new() -> Result<Self, CodecError> {
        Self::new_for(VideoCodec::H264)
    }

    pub fn new_for(codec: VideoCodec) -> Result<Self, CodecError> {
        Self::new_inner(codec, true)
    }

    /// Create a pure CPU software Media Foundation decoder (no DXVA / D3D11 device bound).
    /// Supports full H.264 Baseline, Main, and High Profile (including 8x8 DCT), unlike OpenH264.
    pub fn new_software(codec: VideoCodec) -> Result<Self, CodecError> {
        if codec != VideoCodec::H264 {
            return Err(CodecError::HardwareUnavailable(format!(
                "software Media Foundation decoder is only available for H.264 (not {})",
                codec.label()
            )));
        }
        Self::new_inner(codec, false)
    }

    fn new_inner(codec: VideoCodec, use_dxva: bool) -> Result<Self, CodecError> {
        ensure_com_and_mf()?;
        unsafe {
            let clsid = match codec {
                VideoCodec::H264 => &CMSH264DecoderMFT,
                VideoCodec::H265 => &CLSID_MSH265DecoderMFT,
            };
            let transform: IMFTransform =
                CoCreateInstance(clsid, None, CLSCTX_INPROC_SERVER).map_err(|e| {
                    CodecError::HardwareUnavailable(format!(
                        "CoCreateInstance MF {} decoder failed: {e}",
                        codec.label()
                    ))
                })?;

            if let Ok(attrs) = transform.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            if let Ok(api) = transform.cast::<ICodecAPI>() {
                // `CMSH264DecoderMFT` expects `VT_UI4` (1) for `CODECAPI_AVLowLatencyMode`
                // and rejects `VT_BOOL` with `E_INVALIDARG`; fall back to `VT_BOOL` if needed.
                if !set_codec_u32(
                    &api,
                    &CODECAPI_AVLowLatencyMode,
                    "DecoderLowLatencyMode",
                    1,
                ) {
                    let _ = set_codec_bool(
                        &api,
                        &CODECAPI_AVLowLatencyMode,
                        "DecoderLowLatencyMode",
                        true,
                    );
                }
            }

            let dxva = if use_dxva {
                let (device, context, manager) = create_dxgi_manager()?;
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
                            "DXVA D3D manager bind failed on MF {} decoder: {e}",
                            codec.label()
                        ))
                    })?;
                Some(MfDecoderDxva {
                    staging_cache: None,
                    device,
                    context,
                    _manager: manager,
                })
            } else {
                None
            };

            let in_type = MFCreateMediaType()
                .map_err(|e| CodecError::H264(format!("MFCreateMediaType dec in failed: {e}")))?;
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| CodecError::H264(e.to_string()))?;
            in_type
                .SetGUID(&MF_MT_SUBTYPE, &mf_subtype_for(codec))
                .map_err(|e| CodecError::H264(e.to_string()))?;
            transform
                .SetInputType(0, &in_type, 0)
                .map_err(|e| CodecError::H264(format!("decoder SetInputType failed: {e}")))?;

            let mut dec = Self {
                transform,
                dxva,
                provides_samples: true,
                output_buf_size: 4 * 1024 * 1024,
                width: 0,
                height: 0,
                display_offset_x: 0,
                display_offset_y: 0,
                display_width: 0,
                display_height: 0,
                stride: 0,
                sample_index: 0,
                uv_scratch: Vec::new(),
            };
            dec.select_nv12_output_type()?;
            dec.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| CodecError::H264(e.to_string()))?;
            dec.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| CodecError::H264(e.to_string()))?;

            if use_dxva {
                info!(
                    codec = codec.label(),
                    "Windows Media Foundation DXVA hardware decoder initialized"
                );
            } else {
                info!(
                    codec = codec.label(),
                    "Windows Media Foundation CPU software decoder initialized"
                );
            }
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
            self.display_offset_x = 0;
            self.display_offset_y = 0;
            if let Ok(packed) = current.GetUINT64(&MF_MT_FRAME_SIZE) {
                let (w, h) = unpack_u64(packed);
                self.width = w;
                self.height = h;
                self.display_width = w;
                self.display_height = h;
            }
            // Honor macroblock crop aperture including non-zero `OffsetX` / `OffsetY`
            // (e.g. 1920x1088 surface displaying 1920x1080 or shifted crop window).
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
                let ox = align_even(area.OffsetX.value.max(0) as u32);
                let oy = align_even(area.OffsetY.value.max(0) as u32);
                if self.width == 0 || self.height == 0 || (ox < self.width && oy < self.height) {
                    self.display_offset_x = ox;
                    self.display_offset_y = oy;
                    self.display_width = area.Area.cx as u32;
                    self.display_height = area.Area.cy as u32;
                }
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
                ox = self.display_offset_x,
                oy = self.display_offset_y,
                disp_w = self.display_width,
                disp_h = self.display_height,
                stride = self.stride,
                "MF decoder output type set"
            );
            Ok(())
        }
    }

    fn drain_outputs(&mut self, max_iters: usize) -> Result<Option<BgraFrame>, CodecError> {
        let mut latest_frame: Option<BgraFrame> = None;
        unsafe {
            for _ in 0..max_iters {
                let pre_sample = if self.provides_samples {
                    None
                } else {
                    let s = MFCreateSample()
                        .map_err(|e| CodecError::H264(format!("MFCreateSample dec out: {e}")))?;
                    let b = MFCreateMemoryBuffer(self.output_buf_size).map_err(|e| {
                        CodecError::H264(format!("MFCreateMemoryBuffer dec out: {e}"))
                    })?;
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
                            let layout = Nv12SurfaceLayout {
                                width: self.width,
                                height: self.height,
                                stride: self.stride,
                                crop: Nv12CropRect {
                                    offset_x: self.display_offset_x,
                                    offset_y: self.display_offset_y,
                                    width: self.display_width,
                                    height: self.display_height,
                                },
                            };
                            if let Some(frame) = decode_nv12_sample_to_bgra(
                                &sample,
                                self.dxva.as_mut(),
                                layout,
                                &mut self.uv_scratch,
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
                        return Err(CodecError::H264(format!(
                            "MF decoder ProcessOutput failed: {e}"
                        )));
                    }
                }
            }
        }
        Ok(latest_frame)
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
        let mut latest_frame: Option<BgraFrame> = None;

        let mut fed = false;
        for _ in 0..4 {
            match unsafe { self.transform.ProcessInput(0, &input, 0) } {
                Ok(()) => {
                    fed = true;
                    break;
                }
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    // Output queue is full: drain pending decoded frames and retry ProcessInput
                    // instead of flushing/dropping the H.264 packet.
                    if let Some(frame) = self.drain_outputs(16)? {
                        latest_frame = Some(frame);
                    }
                }
                Err(e) => {
                    warn!(error = %e, "MF decoder ProcessInput rejected; flushing");
                    unsafe {
                        let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                    }
                    return Err(CodecError::H264(format!(
                        "MF decoder ProcessInput failed: {e}"
                    )));
                }
            }
        }
        if !fed {
            return Err(CodecError::H264(
                "MF decoder remained MF_E_NOTACCEPTING after draining output".into(),
            ));
        }

        if let Some(frame) = self.drain_outputs(16)? {
            latest_frame = Some(frame);
        }
        Ok(latest_frame)
    }

    fn poll_output(&mut self) -> Result<Option<BgraFrame>, CodecError> {
        self.drain_outputs(8)
    }
}
