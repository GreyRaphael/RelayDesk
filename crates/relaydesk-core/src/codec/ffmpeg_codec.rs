#![cfg(target_os = "windows")]

use crate::codec::{
    BgraFrame, CodecBackend, CodecError, CodecPreference, VideoCodec, VideoDecoder,
    Yuv420Planes, Yuv420Scratch, nv12_to_bgra_with_scratch, yuv420_to_bgra_planes,
};
use std::ffi::{CStr, c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tracing::{debug, info};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
    LoadLibraryExW,
};
use windows::core::{PCWSTR, s};

const EXPECTED_ABI_VERSION: u32 = 1;
const DLL_NAME: &str = "relaydesk_ffdec.dll";
const DLL_ENV_VAR: &str = "RELAYDESK_FFDEC_DLL";

const FFDEC_CODEC_H264: i32 = 0;
const FFDEC_CODEC_H265: i32 = 1;

const FFDEC_MODE_AUTO: i32 = 0;
const FFDEC_MODE_HW_ONLY: i32 = 1;
const FFDEC_MODE_SW_ONLY: i32 = 2;

const FFDEC_BACKEND_SW: i32 = 0;
const FFDEC_BACKEND_D3D11VA: i32 = 1;
const FFDEC_BACKEND_DXVA2: i32 = 2;

const FFDEC_PIX_NV12: i32 = 0;
const FFDEC_PIX_YUV420P: i32 = 1;

const FFDEC_ERR_HW_UNAVAILABLE: i32 = -2;

#[repr(C)]
struct FfDecHandle(c_void);

#[repr(C)]
struct FfDecFrame {
    width: u32,
    height: u32,
    pix_fmt: i32,
    backend: i32,
    full_range: i32,
    planes: [*const u8; 3],
    linesize: [i32; 3],
}

type AbiVersionFn = unsafe extern "C" fn() -> u32;
type ProbeHwFn = unsafe extern "C" fn(codec: i32, out_backend: *mut i32) -> i32;
type CreateFn = unsafe extern "C" fn(
    codec: i32,
    mode: i32,
    out_handle: *mut *mut FfDecHandle,
    out_backend: *mut i32,
    err_buf: *mut c_char,
    err_cap: usize,
) -> i32;
type DecodeFn = unsafe extern "C" fn(
    handle: *mut FfDecHandle,
    data: *const u8,
    len: usize,
    out_frame: *mut FfDecFrame,
    err_buf: *mut c_char,
    err_cap: usize,
) -> i32;
type FlushFn = unsafe extern "C" fn(handle: *mut FfDecHandle);
type DestroyFn = unsafe extern "C" fn(handle: *mut FfDecHandle);

pub(crate) struct FfmpegApi {
    // Kept loaded for the lifetime of the API handle (`free_on_drop` is only false for the
    // process-wide `OnceLock` singleton so active decoders never outlive the DLL).
    module: HMODULE,
    free_on_drop: bool,
    probe_hw: ProbeHwFn,
    create: CreateFn,
    decode: DecodeFn,
    flush: FlushFn,
    destroy: DestroyFn,
}

// SAFETY: Exported C entry points are stateless and safe to call concurrently from distinct
// decoder instances (`FfmpegVideoDecoder` itself stays affine to one decode thread).
unsafe impl Send for FfmpegApi {}
unsafe impl Sync for FfmpegApi {}

impl Drop for FfmpegApi {
    fn drop(&mut self) {
        if self.free_on_drop && !self.module.is_invalid() {
            unsafe {
                let _ = FreeLibrary(self.module);
            }
        }
    }
}

struct ModuleGuard(Option<HMODULE>);

impl ModuleGuard {
    fn disarm(mut self) -> HMODULE {
        self.0.take().expect("ModuleGuard disarmed more than once")
    }
}

impl Drop for ModuleGuard {
    fn drop(&mut self) {
        if let Some(m) = self.0.take()
            && !m.is_invalid()
        {
            unsafe {
                let _ = FreeLibrary(m);
            }
        }
    }
}

unsafe fn resolve_symbol<T: Copy>(module: HMODULE, name: windows::core::PCSTR) -> Result<T, String> {
    let addr = unsafe { GetProcAddress(module, name) }
        .ok_or_else(|| format!("missing export '{}' in {DLL_NAME}", unsafe { name.to_string() }.unwrap_or_default()))?;
    Ok(unsafe { std::mem::transmute_copy::<_, T>(&addr) })
}

pub(crate) fn load_api_from_path(path: &Path) -> Result<FfmpegApi, String> {
    let abs_path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if !abs_path.is_file() {
        return Err(format!("未找到解码库 {}", abs_path.display()));
    }
    let wide: Vec<u16> = abs_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let module = unsafe {
        LoadLibraryExW(
            PCWSTR(wide.as_ptr()),
            None,
            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    }
    .map_err(|e| format!("加载解码库 {} 失败: {e}", abs_path.display()))?;
    let guard = ModuleGuard(Some(module));

    let abi_version: AbiVersionFn = unsafe { resolve_symbol(module, s!("ffdec_abi_version"))? };
    let actual_abi = unsafe { abi_version() };
    if actual_abi != EXPECTED_ABI_VERSION {
        return Err(format!(
            "解码库 {} ABI 版本不匹配（期望 {EXPECTED_ABI_VERSION}，实际 {actual_abi}）",
            abs_path.display()
        ));
    }

    let api = FfmpegApi {
        module: guard.disarm(),
        free_on_drop: true,
        probe_hw: unsafe { resolve_symbol(module, s!("ffdec_probe_hw"))? },
        create: unsafe { resolve_symbol(module, s!("ffdec_create"))? },
        decode: unsafe { resolve_symbol(module, s!("ffdec_decode"))? },
        flush: unsafe { resolve_symbol(module, s!("ffdec_flush"))? },
        destroy: unsafe { resolve_symbol(module, s!("ffdec_destroy"))? },
    };
    Ok(api)
}

fn resolve_dll_path() -> Result<PathBuf, String> {
    let mut checked = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let beside_exe = dir.join(DLL_NAME);
        if beside_exe.is_file() {
            return Ok(beside_exe);
        }
        checked.push(beside_exe.display().to_string());
    }
    if let Some(env_val) = std::env::var_os(DLL_ENV_VAR)
        && !env_val.is_empty()
    {
        let env_path = PathBuf::from(env_val);
        if env_path.is_file() {
            return Ok(env_path);
        }
        checked.push(format!("{DLL_ENV_VAR}={}", env_path.display()));
    }
    Err(format!(
        "未找到 {DLL_NAME}（已检查: {}）；请确保 {DLL_NAME} 与程序位于同一目录",
        if checked.is_empty() {
            DLL_NAME.to_string()
        } else {
            checked.join(", ")
        }
    ))
}

fn ffmpeg_api() -> Result<&'static FfmpegApi, String> {
    static API: OnceLock<Result<FfmpegApi, String>> = OnceLock::new();
    API.get_or_init(|| {
        let path = resolve_dll_path()?;
        let mut api = load_api_from_path(&path)?;
        api.free_on_drop = false;
        info!(path = %path.display(), "loaded FFmpeg decoder DLL");
        Ok(api)
    })
    .as_ref()
    .map_err(Clone::clone)
}

#[inline]
fn codec_id_for(codec: VideoCodec) -> i32 {
    match codec {
        VideoCodec::H264 => FFDEC_CODEC_H264,
        VideoCodec::H265 => FFDEC_CODEC_H265,
    }
}

#[inline]
fn mode_for(pref: CodecPreference) -> i32 {
    match pref {
        CodecPreference::Auto => FFDEC_MODE_AUTO,
        CodecPreference::HardwareOnly => FFDEC_MODE_HW_ONLY,
        CodecPreference::SoftwareOnly => FFDEC_MODE_SW_ONLY,
    }
}

#[inline]
fn backend_from_raw(raw: i32) -> CodecBackend {
    match raw {
        FFDEC_BACKEND_D3D11VA => CodecBackend::FfmpegD3d11va,
        FFDEC_BACKEND_DXVA2 => CodecBackend::FfmpegDxva2,
        _ => CodecBackend::FfmpegSoftware,
    }
}

fn c_err_string(buf: &[c_char]) -> String {
    let bytes = unsafe { CStr::from_ptr(buf.as_ptr()) }.to_bytes();
    String::from_utf8_lossy(bytes).into_owned()
}

pub(crate) fn is_dll_available() -> bool {
    ffmpeg_api().is_ok()
}

pub(crate) fn dll_error() -> Option<String> {
    ffmpeg_api().err()
}

pub(crate) fn probe_hw_backend(codec: VideoCodec) -> Option<CodecBackend> {
    static H264: OnceLock<Option<CodecBackend>> = OnceLock::new();
    static H265: OnceLock<Option<CodecBackend>> = OnceLock::new();
    let slot = match codec {
        VideoCodec::H264 => &H264,
        VideoCodec::H265 => &H265,
    };
    *slot.get_or_init(|| {
        let api = ffmpeg_api().ok()?;
        let mut backend_raw = FFDEC_BACKEND_SW;
        let ok = unsafe { (api.probe_hw)(codec_id_for(codec), &mut backend_raw) } != 0;
        let backend = ok.then(|| backend_from_raw(backend_raw));
        debug!(
            codec = codec.label(),
            supported = ok,
            backend = backend.map(CodecBackend::label).unwrap_or("none"),
            "probed FFmpeg hardware decode capability"
        );
        backend
    })
}

pub(crate) fn supports_hw_h265_decoder() -> bool {
    probe_hw_backend(VideoCodec::H265).is_some()
}

/// Video decoder backed by dynamically loaded `relaydesk_ffdec.dll` (FFmpeg H.264/H.265
/// with D3D11VA -> DXVA2 -> low-latency slice-threaded SW decoding).
pub struct FfmpegVideoDecoder {
    api: &'static FfmpegApi,
    handle: *mut FfDecHandle,
    backend: CodecBackend,
    uv_scratch: Vec<u8>,
    yuv_scratch: Yuv420Scratch,
}

impl Drop for FfmpegVideoDecoder {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                (self.api.destroy)(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}

impl FfmpegVideoDecoder {
    pub fn new(
        codec: VideoCodec,
        pref: CodecPreference,
    ) -> Result<(Self, CodecBackend), CodecError> {
        let api = ffmpeg_api().map_err(CodecError::H264)?;
        let mut handle: *mut FfDecHandle = std::ptr::null_mut();
        let mut backend_raw = FFDEC_BACKEND_SW;
        let mut err_buf = [0 as c_char; 512];
        let rc = unsafe {
            (api.create)(
                codec_id_for(codec),
                mode_for(pref),
                &mut handle,
                &mut backend_raw,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc != 0 || handle.is_null() {
            let msg = c_err_string(&err_buf);
            let detail = if msg.is_empty() {
                format!("FFmpeg {} decoder create failed (code {rc})", codec.label())
            } else {
                msg
            };
            if rc == FFDEC_ERR_HW_UNAVAILABLE {
                return Err(CodecError::HardwareUnavailable(detail));
            }
            return Err(CodecError::H264(detail));
        }

        let backend = backend_from_raw(backend_raw);
        info!(
            codec = codec.label(),
            decoder = backend.label(),
            "FFmpeg video decoder initialized"
        );
        Ok((
            Self {
                api,
                handle,
                backend,
                uv_scratch: Vec::new(),
                yuv_scratch: Yuv420Scratch::default(),
            },
            backend,
        ))
    }
}

fn plane_span(stride: i32, row_w: usize, rows: usize) -> Result<(u32, usize), CodecError> {
    if stride <= 0 || (stride as usize) < row_w || rows == 0 {
        return Err(CodecError::H264(format!(
            "invalid FFmpeg plane stride={stride} for row_w={row_w}, rows={rows}"
        )));
    }
    let span = (rows - 1)
        .checked_mul(stride as usize)
        .and_then(|v| v.checked_add(row_w))
        .ok_or_else(|| CodecError::H264("FFmpeg plane span overflow".into()))?;
    Ok((stride as u32, span))
}

impl VideoDecoder for FfmpegVideoDecoder {
    fn decode(&mut self, nal_annex_b: &[u8]) -> Result<Option<BgraFrame>, CodecError> {
        if nal_annex_b.is_empty() {
            return Ok(None);
        }
        let mut frame = FfDecFrame {
            width: 0,
            height: 0,
            pix_fmt: 0,
            backend: FFDEC_BACKEND_SW,
            full_range: 0,
            planes: [std::ptr::null(); 3],
            linesize: [0; 3],
        };
        let mut err_buf = [0 as c_char; 512];
        let rc = unsafe {
            (self.api.decode)(
                self.handle,
                nal_annex_b.as_ptr(),
                nal_annex_b.len(),
                &mut frame,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };
        if rc < 0 {
            unsafe {
                (self.api.flush)(self.handle);
            }
            let msg = c_err_string(&err_buf);
            return Err(CodecError::H264(if msg.is_empty() {
                format!("FFmpeg decode failed (code {rc})")
            } else {
                msg
            }));
        }
        if rc == 0 {
            return Ok(None);
        }

        let actual_backend = backend_from_raw(frame.backend);
        if actual_backend != self.backend {
            debug!(
                from = self.backend.label(),
                to = actual_backend.label(),
                "FFmpeg decoder backend changed dynamically"
            );
            self.backend = actual_backend;
        }

        let w = frame.width & !1;
        let h = frame.height & !1;
        if w == 0 || h == 0 {
            return Ok(None);
        }

        match frame.pix_fmt {
            FFDEC_PIX_NV12 => {
                if frame.planes[0].is_null() || frame.planes[1].is_null() {
                    return Err(CodecError::H264("FFmpeg returned null NV12 plane".into()));
                }
                let (y_stride, y_len) = plane_span(frame.linesize[0], w as usize, h as usize)?;
                let (uv_stride, uv_len) =
                    plane_span(frame.linesize[1], w as usize, (h as usize) / 2)?;
                let y = unsafe { std::slice::from_raw_parts(frame.planes[0], y_len) };
                let uv = unsafe { std::slice::from_raw_parts(frame.planes[1], uv_len) };
                nv12_to_bgra_with_scratch(y, y_stride, uv, uv_stride, w, h, &mut self.uv_scratch)
                    .map(Some)
            }
            FFDEC_PIX_YUV420P => {
                if frame.planes[0].is_null()
                    || frame.planes[1].is_null()
                    || frame.planes[2].is_null()
                {
                    return Err(CodecError::H264("FFmpeg returned null YUV420P plane".into()));
                }
                let uv_w = (w as usize) / 2;
                let uv_h = (h as usize) / 2;
                let (y_stride, y_len) = plane_span(frame.linesize[0], w as usize, h as usize)?;
                let (u_stride, u_len) = plane_span(frame.linesize[1], uv_w, uv_h)?;
                let (v_stride, v_len) = plane_span(frame.linesize[2], uv_w, uv_h)?;
                let planes = Yuv420Planes {
                    y: unsafe { std::slice::from_raw_parts(frame.planes[0], y_len) },
                    y_stride,
                    u: unsafe { std::slice::from_raw_parts(frame.planes[1], u_len) },
                    u_stride,
                    v: unsafe { std::slice::from_raw_parts(frame.planes[2], v_len) },
                    v_stride,
                    width: w,
                    height: h,
                    full_range: frame.full_range != 0,
                };
                yuv420_to_bgra_planes(planes, &mut self.yuv_scratch).map(Some)
            }
            other => Err(CodecError::H264(format!(
                "unsupported FFmpeg pixel format code: {other}"
            ))),
        }
    }

    fn active_backend(&self) -> Option<CodecBackend> {
        Some(self.backend)
    }
}
