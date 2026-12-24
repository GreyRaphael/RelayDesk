#![cfg(target_os = "windows")]

use crate::capture::{CursorShapeData, CursorUpdate, ScreenCapturer};
use crate::codec::BgraFrame;
use crate::input::InputInjector;
use crate::platform::{
    MonitorRect, convert_dxgi_pointer_to_bgra, monitor_norm_to_virtual_abs, norm_to_win32_abs,
    windows_service,
};
use anyhow::{Context, Result};
use relaydesk_proto::{DisplayInfo, MouseButton, UnifiedKeyCode};
use std::cell::Cell;
use std::mem::size_of;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE, HMODULE, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, IDXGIAdapter, IDXGIDevice, IDXGIOutput, IDXGIOutput1,
    IDXGIOutputDuplication,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GdiFlush,
    GetDC, GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITORINFO, ReleaseDC, SRCCOPY,
    SelectObject,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_DWORD, REG_VALUE_TYPE, RegCloseKey,
    RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_CREATEMENU,
    DESKTOP_CREATEWINDOW, DESKTOP_ENUMERATE, DESKTOP_HOOKCONTROL, DESKTOP_READOBJECTS,
    DESKTOP_SWITCHDESKTOP, DESKTOP_WRITEOBJECTS, GetThreadDesktop, GetUserObjectInformationW,
    HDESK, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC,
    MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL,
    MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT, MapVirtualKeyW, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo,
    GetSystemMetrics, HWND_BROADCAST, ICONINFO, SC_MONITORPOWER, SM_CXSCREEN, SM_CXVIRTUALSCREEN,
    SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SendNotifyMessageW,
    WM_SYSCOMMAND,
};
use windows::core::{BOOL, Interface, s, w};

const XBUTTON1_DATA: u32 = 0x0001;
const XBUTTON2_DATA: u32 = 0x0002;
const WHEEL_DELTA: f32 = 120.0;
/// If DXGI Desktop Duplication yields zero real frames within this window after startup or
/// display switch (typical on headless Win10 hosts or sleeping monitors), switch to GDI fallback.
const DXGI_FIRST_FRAME_GRACE: Duration = Duration::from_millis(250);
/// Periodically re-probe DXGI while running in GDI fallback so plugging in a monitor or waking
/// DWM transparently upgrades back to zero-copy GPU duplication.
const DXGI_REPROBE_INTERVAL: Duration = Duration::from_secs(3);

/// Wake a sleeping display / headless DWM pipeline and prevent Windows from turning off the
/// display while a remote control session is active on the calling thread.
fn wake_windows_display() {
    unsafe {
        let _ = SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
        // Non-blocking broadcast to exit monitor power-off / DPMS sleep.
        let _ = SendNotifyMessageW(
            HWND_BROADCAST,
            WM_SYSCOMMAND,
            WPARAM(SC_MONITORPOWER as usize),
            LPARAM(-1),
        );
        // Zero-delta relative mouse nudge to wake Windows idle display timers without moving cursor.
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        let _ = SendInput(&[input], size_of::<INPUT>() as i32);
    }
}

fn release_display_awake() {
    unsafe {
        let _ = SetThreadExecutionState(ES_CONTINUOUS);
    }
}

fn enumerate_gdi_displays() -> Vec<(DisplayInfo, MonitorRect)> {
    unsafe extern "system" fn enum_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rc: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let out = unsafe { &mut *(data.0 as *mut Vec<(DisplayInfo, MonitorRect)>) };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(hmon, &mut info).as_bool() } {
            let r = info.rcMonitor;
            let w = (r.right - r.left).max(1) as u32;
            let h = (r.bottom - r.top).max(1) as u32;
            let idx = out.len() as u32;
            let primary = (info.dwFlags & 1) != 0 || (r.left == 0 && r.top == 0);
            out.push((
                DisplayInfo {
                    index: idx,
                    name: if primary {
                        format!("Display {} (Primary)", idx + 1)
                    } else {
                        format!("Display {}", idx + 1)
                    },
                    width: w,
                    height: h,
                    x: r.left,
                    y: r.top,
                    primary,
                },
                MonitorRect {
                    left: r.left,
                    top: r.top,
                    right: r.right,
                    bottom: r.bottom,
                },
            ));
        }
        BOOL(1)
    }

    let mut list: Vec<(DisplayInfo, MonitorRect)> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_proc),
            LPARAM(&mut list as *mut _ as isize),
        );
    }
    if !list.is_empty() {
        return list;
    }

    // Fallback to virtual screen or primary metrics when no monitor handle is enumerated.
    let (left, top, w, h) = unsafe {
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if vw > 0 && vh > 0 {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                vw as u32,
                vh as u32,
            )
        } else {
            let pw = GetSystemMetrics(SM_CXSCREEN).max(1024) as u32;
            let ph = GetSystemMetrics(SM_CYSCREEN).max(768) as u32;
            (0, 0, pw, ph)
        }
    };
    vec![(
        DisplayInfo {
            index: 0,
            name: "Display 1 (GDI)".to_string(),
            width: w,
            height: h,
            x: left,
            y: top,
            primary: true,
        },
        MonitorRect {
            left,
            top,
            right: left + w as i32,
            bottom: top + h as i32,
        },
    )]
}

/// Reusable Win32 GDI `BitBlt` capture surface used as an automatic fallback when DXGI
/// Desktop Duplication is unavailable or starved (e.g. headless Win10 hosts with no monitor).
struct GdiCaptureSurface {
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    bits_ptr: *mut u8,
    width: u32,
    height: u32,
}

impl Drop for GdiCaptureSurface {
    fn drop(&mut self) {
        unsafe {
            if !self.mem_dc.is_invalid() {
                if !self.old_obj.is_invalid() {
                    let _ = SelectObject(self.mem_dc, self.old_obj);
                }
                if !self.bitmap.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
                }
                let _ = DeleteDC(self.mem_dc);
            }
        }
    }
}

impl GdiCaptureSurface {
    fn create(width: u32, height: u32) -> Result<Self> {
        let w = width.max(1);
        let h = height.max(1);
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                anyhow::bail!("GetDC(NULL) failed");
            }
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            if mem_dc.is_invalid() {
                let _ = ReleaseDC(None, screen_dc);
                anyhow::bail!("CreateCompatibleDC failed");
            }

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    // Negative height selects a top-down BGRA DIB matching our frame layout.
                    biHeight: -(h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let bitmap = match CreateDIBSection(
                Some(mem_dc),
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            ) {
                Ok(bmp) => bmp,
                Err(e) => {
                    let _ = DeleteDC(mem_dc);
                    let _ = ReleaseDC(None, screen_dc);
                    return Err(e).context("CreateDIBSection failed");
                }
            };
            let _ = ReleaseDC(None, screen_dc);
            if bitmap.is_invalid() || bits.is_null() {
                if !bitmap.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(bitmap.0));
                }
                let _ = DeleteDC(mem_dc);
                anyhow::bail!("CreateDIBSection returned null bitmap or bits");
            }
            let old_obj = SelectObject(mem_dc, HGDIOBJ(bitmap.0));
            Ok(Self {
                mem_dc,
                bitmap,
                old_obj,
                bits_ptr: bits as *mut u8,
                width: w,
                height: h,
            })
        }
    }

    fn capture_rect(
        &mut self,
        rect: MonitorRect,
        recycled_bgra: &mut Option<Vec<u8>>,
    ) -> Result<BgraFrame> {
        let w = self.width;
        let h = self.height;
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                anyhow::bail!("GetDC(NULL) failed during GDI capture");
            }
            let blt_res = BitBlt(
                self.mem_dc,
                0,
                0,
                w as i32,
                h as i32,
                Some(screen_dc),
                rect.left,
                rect.top,
                SRCCOPY | CAPTUREBLT,
            )
            .or_else(|_| {
                BitBlt(
                    self.mem_dc,
                    0,
                    0,
                    w as i32,
                    h as i32,
                    Some(screen_dc),
                    rect.left,
                    rect.top,
                    SRCCOPY,
                )
            });
            let _ = ReleaseDC(None, screen_dc);
            blt_res.context("GDI BitBlt failed")?;

            // Composite the live cursor onto the GDI surface so remote pointer movement stays
            // clearly visible even when DXGI pointer updates are unavailable on headless hosts.
            let mut ci = CURSORINFO {
                cbSize: size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            if GetCursorInfo(&mut ci).is_ok()
                && (ci.flags.0 & CURSOR_SHOWING.0) != 0
                && !ci.hCursor.is_invalid()
            {
                let mut hx = 0i32;
                let mut hy = 0i32;
                let mut ii = ICONINFO::default();
                if GetIconInfo(windows::Win32::UI::WindowsAndMessaging::HICON(ci.hCursor.0), &mut ii).is_ok() {
                    hx = ii.xHotspot as i32;
                    hy = ii.yHotspot as i32;
                    if !ii.hbmMask.is_invalid() {
                        let _ = DeleteObject(HGDIOBJ(ii.hbmMask.0));
                    }
                    if !ii.hbmColor.is_invalid() {
                        let _ = DeleteObject(HGDIOBJ(ii.hbmColor.0));
                    }
                }
                let cx = ci.ptScreenPos.x - rect.left - hx;
                let cy = ci.ptScreenPos.y - rect.top - hy;
                if cx >= -64 && cy >= -64 && cx < (w as i32) + 64 && cy < (h as i32) + 64 {
                    let _ = DrawIconEx(
                        self.mem_dc,
                        cx,
                        cy,
                        windows::Win32::UI::WindowsAndMessaging::HICON(ci.hCursor.0),
                        0,
                        0,
                        0,
                        None,
                        DI_NORMAL,
                    );
                }
            }

            let _ = GdiFlush();

            let row_bytes = (w as usize) * 4;
            let total_bytes = row_bytes * (h as usize);
            let mut bgra = recycled_bgra.take().unwrap_or_default();
            if bgra.len() != total_bytes {
                bgra.resize(total_bytes, 0);
            }
            let src = std::slice::from_raw_parts(self.bits_ptr, total_bytes);
            bgra.copy_from_slice(src);

            Ok(BgraFrame {
                width: w,
                height: h,
                stride: row_bytes,
                data: bgra,
            })
        }
    }
}

fn desktop_name(desk: HDESK) -> Option<String> {
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr() as *mut _),
            (buf.len() * size_of::<u16>()) as u32,
            Some(&mut needed),
        )
        .ok()?;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

thread_local! {
    static OWNED_HDESK: Cell<*mut std::ffi::c_void> = const { Cell::new(std::ptr::null_mut()) };
}

/// Switch the calling thread onto Windows's active input desktop (`Default` or `Winlogon`).
/// Required for capturing and injecting input on UAC ConsentUI prompts and the lock screen
/// when running as a `LocalSystem` service worker.
/// Returns `true` if the thread switched desktops.
pub fn sync_thread_to_input_desktop() -> bool {
    let access = DESKTOP_ACCESS_FLAGS(
        DESKTOP_CREATEMENU.0
            | DESKTOP_CREATEWINDOW.0
            | DESKTOP_ENUMERATE.0
            | DESKTOP_HOOKCONTROL.0
            | DESKTOP_WRITEOBJECTS.0
            | DESKTOP_READOBJECTS.0
            | DESKTOP_SWITCHDESKTOP.0,
    );
    unsafe {
        let Ok(input) = OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access) else {
            return false;
        };
        let Ok(current) = GetThreadDesktop(GetCurrentThreadId()) else {
            let _ = CloseDesktop(input);
            return false;
        };

        let cur_name = desktop_name(current);
        let inp_name = desktop_name(input);
        if cur_name.is_some() && cur_name == inp_name {
            let _ = CloseDesktop(input);
            return false;
        }

        if SetThreadDesktop(input).is_ok() {
            debug!(from = ?cur_name, to = ?inp_name, "switched thread to active input desktop");
            // Never close the initial system-owned handle from GetThreadDesktop;
            // only close an HDESK we previously opened via OpenInputDesktop.
            OWNED_HDESK.with(|slot| {
                let prev = slot.replace(input.0);
                if !prev.is_null() {
                    let _ = CloseDesktop(HDESK(prev));
                }
            });
            true
        } else {
            let _ = CloseDesktop(input);
            false
        }
    }
}

/// Invoke Win32 `SendSAS(FALSE)` locally via `sas.dll` (must run as `LocalSystem` service).
/// Temporarily enables `SoftwareSASGeneration = 1` if policy disables it, then restores it.
pub fn invoke_send_sas_local() -> Result<()> {
    type SendSasFn = unsafe extern "system" fn(as_user: BOOL);

    unsafe {
        let module = LoadLibraryW(w!("sas.dll")).context("LoadLibraryW(sas.dll) failed")?;
        let proc = GetProcAddress(module, s!("SendSAS"))
            .context("GetProcAddress(SendSAS) not found in sas.dll")?;
        let send_sas: SendSasFn = std::mem::transmute(proc);

        let mut policy_key = HKEY::default();
        let mut original_val: Option<Option<u32>> = None;

        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Policies\System"),
            None,
            KEY_READ | KEY_WRITE,
            &mut policy_key,
        ) == ERROR_SUCCESS
        {
            let mut val_type = REG_VALUE_TYPE(0);
            let mut buf = [0u8; 4];
            let mut buf_len = buf.len() as u32;
            let query_res = RegQueryValueExW(
                policy_key,
                w!("SoftwareSASGeneration"),
                None,
                Some(&mut val_type),
                Some(buf.as_mut_ptr()),
                Some(&mut buf_len),
            );
            let current = (query_res == ERROR_SUCCESS && buf_len == 4)
                .then(|| u32::from_le_bytes(buf));

            if current != Some(1) && current != Some(3) {
                original_val = Some(current);
                let one = 1u32.to_le_bytes();
                let _ = RegSetValueExW(
                    policy_key,
                    w!("SoftwareSASGeneration"),
                    None,
                    REG_DWORD,
                    Some(&one),
                );
            }
        }

        info!("invoking SendSAS(FALSE)");
        send_sas(BOOL(0));

        if !policy_key.is_invalid() {
            if let Some(prev) = original_val {
                match prev {
                    Some(v) => {
                        let bytes = v.to_le_bytes();
                        let _ = RegSetValueExW(
                            policy_key,
                            w!("SoftwareSASGeneration"),
                            None,
                            REG_DWORD,
                            Some(&bytes),
                        );
                    }
                    None => {
                        let _ = RegDeleteValueW(policy_key, w!("SoftwareSASGeneration"));
                    }
                }
            }
            let _ = RegCloseKey(policy_key);
        }
    }
    Ok(())
}

struct DuplicationState {
    _device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    width: u32,
    height: u32,
    rect: MonitorRect,
    displays: Vec<DisplayInfo>,
    active_index: u32,
}

/// Shared active monitor rectangle updated by `WindowsDxgiCapturer` whenever the user
/// switches displays and read by `WindowsInputInjector` to map mouse coordinates accurately.
type ActiveMonitorShared = Arc<Mutex<MonitorRect>>;

/// Create a paired DXGI multi-monitor capturer and virtual-desktop-aware Win32 input injector.
pub fn open_windows_host_session() -> Result<(WindowsDxgiCapturer, WindowsInputInjector)> {
    let shared_mon: ActiveMonitorShared = Arc::new(Mutex::new(MonitorRect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    }));
    let capturer = WindowsDxgiCapturer::new_with_shared(Arc::clone(&shared_mon))?;
    let injector = WindowsInputInjector::with_shared_monitor(shared_mon);
    Ok((capturer, injector))
}

/// Low-latency Windows 10+ screen capturer using DXGI Desktop Duplication with automatic
/// Win32 GDI `BitBlt` fallback for headless hosts (no physical monitor) or sleeping displays.
/// Supports multi-monitor enumeration/switching, hardware cursor shape & position capture,
/// display wake/keep-awake, and automatic secure-desktop switching (UAC / Winlogon).
pub struct WindowsDxgiCapturer {
    state: Option<DuplicationState>,
    gdi: Option<GdiCaptureSurface>,
    gdi_fallback_active: bool,
    last_gdi_frame: Vec<u8>,
    last_dims: (u32, u32),
    active_rect: MonitorRect,
    displays: Vec<DisplayInfo>,
    active_index: u32,
    shared_monitor: ActiveMonitorShared,
    captured_first_frame: bool,
    dxgi_wait_started_at: Instant,
    last_dxgi_reprobe_at: Instant,
    awake_applied_on_thread: bool,
    pointer_buf: Vec<u8>,
    cursor_updates: Vec<CursorUpdate>,
    recycled_bgra: Option<Vec<u8>>,
}

// DXGI/D3D11/GDI handles are used exclusively on the dedicated capture OS thread.
unsafe impl Send for WindowsDxgiCapturer {}

impl Drop for WindowsDxgiCapturer {
    fn drop(&mut self) {
        if self.awake_applied_on_thread {
            release_display_awake();
        }
    }
}

impl WindowsDxgiCapturer {
    pub fn new() -> Result<Self> {
        let shared_mon = Arc::new(Mutex::new(MonitorRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        }));
        Self::new_with_shared(shared_mon)
    }

    fn new_with_shared(shared_monitor: ActiveMonitorShared) -> Result<Self> {
        let _ = sync_thread_to_input_desktop();
        wake_windows_display();
        let now = Instant::now();

        match init_duplication(0) {
            Ok(state) => {
                let last_dims = (state.width, state.height);
                let active_rect = state.rect;
                let displays = state.displays.clone();
                let active_index = state.active_index;
                if let Ok(mut g) = shared_monitor.lock() {
                    *g = active_rect;
                }
                Ok(Self {
                    state: Some(state),
                    gdi: None,
                    gdi_fallback_active: false,
                    last_gdi_frame: Vec::new(),
                    last_dims,
                    active_rect,
                    displays,
                    active_index,
                    shared_monitor,
                    captured_first_frame: false,
                    dxgi_wait_started_at: now,
                    last_dxgi_reprobe_at: now,
                    awake_applied_on_thread: false,
                    pointer_buf: Vec::new(),
                    cursor_updates: Vec::new(),
                    recycled_bgra: None,
                })
            }
            Err(e) => {
                warn!(
                    error = %e,
                    "DXGI Desktop Duplication unavailable (headless/inactive display); starting with GDI BitBlt fallback"
                );
                let gdi_list = enumerate_gdi_displays();
                let displays: Vec<DisplayInfo> =
                    gdi_list.iter().map(|(d, _)| d.clone()).collect();
                let active_rect = gdi_list[0].1;
                let last_dims = (active_rect.width() as u32, active_rect.height() as u32);
                if let Ok(mut g) = shared_monitor.lock() {
                    *g = active_rect;
                }
                Ok(Self {
                    state: None,
                    gdi: None,
                    gdi_fallback_active: true,
                    last_gdi_frame: Vec::new(),
                    last_dims,
                    active_rect,
                    displays,
                    active_index: 0,
                    shared_monitor,
                    captured_first_frame: false,
                    dxgi_wait_started_at: now,
                    last_dxgi_reprobe_at: now,
                    awake_applied_on_thread: false,
                    pointer_buf: Vec::new(),
                    cursor_updates: Vec::new(),
                    recycled_bgra: None,
                })
            }
        }
    }

    fn refresh_gdi_displays(&mut self) {
        let gdi_list = enumerate_gdi_displays();
        let clamped = (self.active_index as usize).min(gdi_list.len().saturating_sub(1));
        self.displays = gdi_list.iter().map(|(d, _)| d.clone()).collect();
        self.active_index = clamped as u32;
        self.active_rect = gdi_list[clamped].1;
        self.last_dims = (
            self.active_rect.width() as u32,
            self.active_rect.height() as u32,
        );
        if let Ok(mut g) = self.shared_monitor.lock() {
            *g = self.active_rect;
        }
    }

    fn try_ensure_dxgi(&mut self) -> bool {
        if self.state.is_some() {
            return true;
        }
        if self.gdi_fallback_active && self.last_dxgi_reprobe_at.elapsed() < DXGI_REPROBE_INTERVAL {
            return false;
        }
        self.last_dxgi_reprobe_at = Instant::now();
        let _ = sync_thread_to_input_desktop();
        match init_duplication(self.active_index) {
            Ok(rebuilt) => {
                self.last_dims = (rebuilt.width, rebuilt.height);
                self.active_rect = rebuilt.rect;
                self.displays = rebuilt.displays.clone();
                self.active_index = rebuilt.active_index;
                self.dxgi_wait_started_at = Instant::now();
                if let Ok(mut g) = self.shared_monitor.lock() {
                    *g = rebuilt.rect;
                }
                self.state = Some(rebuilt);
                true
            }
            Err(e) => {
                debug!(error = %e, "DXGI duplication probe failed; continuing with GDI fallback");
                if !self.gdi_fallback_active {
                    self.enter_gdi_fallback();
                }
                self.refresh_gdi_displays();
                false
            }
        }
    }

    fn enter_gdi_fallback(&mut self) {
        if !self.gdi_fallback_active {
            info!(
                "DXGI produced no desktop frames (headless or sleeping display); activating GDI BitBlt fallback"
            );
            self.gdi_fallback_active = true;
            // Hide any remote hardware cursor overlay because GDI composites the cursor directly.
            self.cursor_updates.push(CursorUpdate::Position {
                x_norm: 0.0,
                y_norm: 0.0,
                visible: false,
            });
        }
    }

    fn capture_gdi_frame(&mut self) -> Result<Option<BgraFrame>> {
        let w = self.active_rect.width().max(1) as u32;
        let h = self.active_rect.height().max(1) as u32;
        let need_new = self
            .gdi
            .as_ref()
            .is_none_or(|g| g.width != w || g.height != h);
        if need_new {
            self.gdi = Some(GdiCaptureSurface::create(w, h)?);
            self.last_dims = (w, h);
            self.last_gdi_frame.clear();
        }
        let surface = self.gdi.as_mut().context("GDI capture surface missing")?;
        let frame = surface.capture_rect(self.active_rect, &mut self.recycled_bgra)?;

        // Skip unchanged frames in GDI mode to keep idle CPU & bitrate near zero while still
        // allowing `host.rs` to serve explicit IDR requests from `cached_frame`.
        if self.captured_first_frame
            && self.last_gdi_frame.len() == frame.data.len()
            && self.last_gdi_frame.as_slice() == frame.data.as_slice()
        {
            self.recycled_bgra = Some(frame.data);
            return Ok(None);
        }

        self.last_gdi_frame.clear();
        self.last_gdi_frame.extend_from_slice(&frame.data);
        self.captured_first_frame = true;
        Ok(Some(frame))
    }
}

fn init_duplication(requested_index: u32) -> Result<DuplicationState> {
    unsafe {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let feature_levels = [D3D_FEATURE_LEVEL_11_0];
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .context("D3D11CreateDevice failed")?;

        let device = device.context("D3D11 device is null")?;
        let context = context.context("D3D11 immediate context is null")?;

        let dxgi_device: IDXGIDevice = device.cast().context("cast IDXGIDevice failed")?;
        let adapter: IDXGIAdapter = dxgi_device
            .GetAdapter()
            .context("IDXGIDevice::GetAdapter failed")?;

        let mut outputs: Vec<(IDXGIOutput, DisplayInfo, MonitorRect)> = Vec::new();
        for raw_idx in 0u32..16 {
            let Ok(output) = adapter.EnumOutputs(raw_idx) else {
                break;
            };
            let Ok(desc) = output.GetDesc() else {
                continue;
            };
            if !desc.AttachedToDesktop.as_bool() {
                continue;
            }
            let r = desc.DesktopCoordinates;
            let w = (r.right - r.left).max(1) as u32;
            let h = (r.bottom - r.top).max(1) as u32;
            let idx = outputs.len() as u32;
            let primary = r.left == 0 && r.top == 0;
            let display = DisplayInfo {
                index: idx,
                name: if primary {
                    format!("Display {} (Primary)", idx + 1)
                } else {
                    format!("Display {}", idx + 1)
                },
                width: w,
                height: h,
                x: r.left,
                y: r.top,
                primary,
            };
            let rect = MonitorRect {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            };
            outputs.push((output, display, rect));
        }

        if outputs.is_empty() {
            anyhow::bail!("no attached display output found");
        }

        let active_index = (requested_index as usize).min(outputs.len() - 1) as u32;
        let displays: Vec<DisplayInfo> = outputs.iter().map(|(_, d, _)| d.clone()).collect();
        let (selected_output, _, selected_rect) = outputs.swap_remove(active_index as usize);
        let output1: IDXGIOutput1 = selected_output
            .cast()
            .context("cast IDXGIOutput1 failed")?;

        let duplication = output1
            .DuplicateOutput(&device)
            .context("DuplicateOutput failed (ensure user or Winlogon desktop is active)")?;

        let desc = duplication.GetDesc();
        let width = desc.ModeDesc.Width;
        let height = desc.ModeDesc.Height;

        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };

        let mut staging: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&tex_desc, None, Some(&mut staging))
            .context("CreateTexture2D staging failed")?;
        let staging = staging.context("staging texture is null")?;

        info!(
            active_index,
            total_displays = displays.len(),
            width,
            height,
            "DXGI Desktop Duplication initialized"
        );
        Ok(DuplicationState {
            _device: device,
            context,
            duplication,
            staging,
            width,
            height,
            rect: selected_rect,
            displays,
            active_index,
        })
    }
}

impl ScreenCapturer for WindowsDxgiCapturer {
    fn dimensions(&self) -> (u32, u32) {
        self.last_dims
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        self.displays.clone()
    }

    fn active_display_index(&self) -> u32 {
        self.active_index
    }

    fn select_display(&mut self, index: u32) -> Result<()> {
        let clamped = if self.displays.is_empty() {
            0
        } else {
            index.min((self.displays.len() - 1) as u32)
        };
        if clamped != self.active_index || self.state.is_none() {
            self.active_index = clamped;
            self.state = None;
            self.captured_first_frame = false;
            self.last_gdi_frame.clear();
            self.dxgi_wait_started_at = Instant::now();
            self.last_dxgi_reprobe_at = Instant::now() - DXGI_REPROBE_INTERVAL;
            if !self.try_ensure_dxgi() {
                self.refresh_gdi_displays();
            }
        }
        Ok(())
    }

    fn take_cursor_updates(&mut self) -> Vec<CursorUpdate> {
        std::mem::take(&mut self.cursor_updates)
    }

    fn reports_idle_frames(&self) -> bool {
        true
    }

    fn recycle_frame(&mut self, frame: BgraFrame) {
        self.recycled_bgra = Some(frame.data);
    }

    fn capture_frame(&mut self) -> Result<Option<BgraFrame>> {
        // Ensure the dedicated capture thread holds the display keep-awake state.
        if !self.awake_applied_on_thread {
            wake_windows_display();
            self.awake_applied_on_thread = true;
        }

        // Proactively detect UAC / Winlogon desktop switches and rebind DXGI.
        if sync_thread_to_input_desktop() {
            self.state = None;
            self.captured_first_frame = false;
            self.last_gdi_frame.clear();
            self.dxgi_wait_started_at = Instant::now();
            self.last_dxgi_reprobe_at = Instant::now() - DXGI_REPROBE_INTERVAL;
        }

        let has_dxgi = self.try_ensure_dxgi();
        if has_dxgi {
            // Borrow disjoint fields cleanly so cursor buffers and state can be mutated together.
            let mut access_lost = false;
            let mut dxgi_error = false;
            let mut got_dxgi_frame: Option<BgraFrame> = None;
            let gdi_active = self.gdi_fallback_active;
            let acquire_timeout_ms = if gdi_active { 0 } else { 33 };

            {
                let state = self
                    .state
                    .as_mut()
                    .context("DXGI duplication state unavailable")?;
                let pointer_buf = &mut self.pointer_buf;
                let cursor_updates = &mut self.cursor_updates;
                let recycled_bgra = &mut self.recycled_bgra;
                let state_w = state.width;
                let state_h = state.height;

                unsafe {
                    let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                    let mut desktop_resource = None;

                    match state.duplication.AcquireNextFrame(
                        acquire_timeout_ms,
                        &mut frame_info,
                        &mut desktop_resource,
                    ) {
                        Ok(()) => {
                            // 1. Capture hardware cursor shape/position updates when running DXGI.
                            if !gdi_active {
                                if frame_info.PointerShapeBufferSize > 0 {
                                    let needed = frame_info.PointerShapeBufferSize as usize;
                                    if pointer_buf.len() < needed {
                                        pointer_buf.resize(needed, 0);
                                    }
                                    let mut req_size = 0u32;
                                    let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
                                    if state
                                        .duplication
                                        .GetFramePointerShape(
                                            frame_info.PointerShapeBufferSize,
                                            pointer_buf.as_mut_ptr().cast(),
                                            &mut req_size,
                                            &mut shape_info,
                                        )
                                        .is_ok()
                                    {
                                        let len = (req_size as usize).min(pointer_buf.len());
                                        if let Some((cw, ch, bgra)) = convert_dxgi_pointer_to_bgra(
                                            shape_info.Type,
                                            shape_info.Width,
                                            shape_info.Height,
                                            shape_info.Pitch,
                                            &pointer_buf[..len],
                                        ) {
                                            cursor_updates.push(CursorUpdate::Shape(
                                                CursorShapeData {
                                                    width: cw,
                                                    height: ch,
                                                    hotspot_x: shape_info.HotSpot.x,
                                                    hotspot_y: shape_info.HotSpot.y,
                                                    bgra,
                                                },
                                            ));
                                        }
                                    }
                                }

                                if frame_info.LastMouseUpdateTime != 0 {
                                    let visible = frame_info.PointerPosition.Visible.as_bool();
                                    let x_norm = (frame_info.PointerPosition.Position.x as f32
                                        / (state_w.max(1) as f32))
                                        .clamp(0.0, 1.0);
                                    let y_norm = (frame_info.PointerPosition.Position.y as f32
                                        / (state_h.max(1) as f32))
                                        .clamp(0.0, 1.0);
                                    cursor_updates.push(CursorUpdate::Position {
                                        x_norm,
                                        y_norm,
                                        visible,
                                    });
                                }
                            }

                            // Never copy the DXGI texture when `LastPresentTime == 0` and
                            // `AccumulatedFrames == 0`: on Windows 10 the initial pre-present
                            // surface is often uninitialized/all-black.
                            let desktop_changed = frame_info.LastPresentTime != 0
                                || frame_info.AccumulatedFrames > 0;
                            if desktop_changed {
                                if let Some(resource) = desktop_resource {
                                    let copy_result = (|| -> Result<BgraFrame> {
                                        let frame_tex: ID3D11Texture2D = resource
                                            .cast()
                                            .context("cast acquired resource to Texture2D")?;
                                        state.context.CopyResource(&state.staging, &frame_tex);

                                        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                                        state
                                            .context
                                            .Map(
                                                &state.staging,
                                                0,
                                                D3D11_MAP_READ,
                                                0,
                                                Some(&mut mapped),
                                            )
                                            .context("D3D11 Map staging failed")?;

                                        let width = state_w as usize;
                                        let height = state_h as usize;
                                        let row_bytes = width * 4;
                                        let total_bytes = row_bytes * height;
                                        let pitch = mapped.RowPitch as usize;
                                        let mut bgra = recycled_bgra.take().unwrap_or_default();
                                        if bgra.len() != total_bytes {
                                            bgra.resize(total_bytes, 0);
                                        }

                                        let src_base = mapped.pData as *const u8;
                                        if pitch == row_bytes {
                                            let src_all =
                                                std::slice::from_raw_parts(src_base, total_bytes);
                                            bgra.copy_from_slice(src_all);
                                        } else {
                                            for y in 0..height {
                                                let src_row = std::slice::from_raw_parts(
                                                    src_base.add(y * pitch),
                                                    row_bytes,
                                                );
                                                bgra[y * row_bytes..(y + 1) * row_bytes]
                                                    .copy_from_slice(src_row);
                                            }
                                        }

                                        state.context.Unmap(&state.staging, 0);

                                        Ok(BgraFrame {
                                            width: state_w,
                                            height: state_h,
                                            stride: row_bytes,
                                            data: bgra,
                                        })
                                    })();
                                    let _ = state.duplication.ReleaseFrame();
                                    match copy_result {
                                        Ok(frame) => got_dxgi_frame = Some(frame),
                                        Err(e) => {
                                            warn!(error = %e, "DXGI frame copy failed; using GDI fallback");
                                            dxgi_error = true;
                                        }
                                    }
                                } else {
                                    let _ = state.duplication.ReleaseFrame();
                                }
                            } else {
                                let _ = state.duplication.ReleaseFrame();
                            }
                        }
                        Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
                        Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                            warn!(
                                "DXGI_ERROR_ACCESS_LOST (resolution/UAC/lock-screen switch); reinitializing"
                            );
                            access_lost = true;
                        }
                        Err(e) => {
                            warn!(error = %e, "AcquireNextFrame failed; falling back to GDI");
                            dxgi_error = true;
                        }
                    }
                }
            }

            if let Some(frame) = got_dxgi_frame {
                if self.gdi_fallback_active {
                    info!("DXGI Desktop Duplication became active; switching back from GDI fallback");
                    self.gdi_fallback_active = false;
                    self.last_gdi_frame.clear();
                }
                self.captured_first_frame = true;
                return Ok(Some(frame));
            }

            if access_lost || dxgi_error {
                self.state = None;
                let _ = sync_thread_to_input_desktop();
                self.dxgi_wait_started_at = Instant::now();
                if dxgi_error {
                    self.enter_gdi_fallback();
                }
            }
        }

        // Engage GDI BitBlt fallback whenever DXGI is unavailable OR has yielded zero real
        // desktop frames within the startup grace window (headless Win10 / sleeping monitor).
        if self.gdi_fallback_active
            || (!self.captured_first_frame
                && self.dxgi_wait_started_at.elapsed() >= DXGI_FIRST_FRAME_GRACE)
        {
            self.enter_gdi_fallback();
            return self.capture_gdi_frame();
        }

        Ok(None)
    }
}

/// Windows input injector backed by Win32 `SendInput`, with multi-monitor virtual desktop
/// coordinate mapping, automatic secure-desktop switching (`Winlogon` / UAC), and `SendSAS`.
pub struct WindowsInputInjector {
    active_monitor: ActiveMonitorShared,
}

impl WindowsInputInjector {
    pub fn new() -> Self {
        Self::with_shared_monitor(Arc::new(Mutex::new(MonitorRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        })))
    }

    fn with_shared_monitor(active_monitor: ActiveMonitorShared) -> Self {
        let _ = sync_thread_to_input_desktop();
        Self { active_monitor }
    }

    fn send_mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, mouse_data: u32) {
        let _ = sync_thread_to_input_desktop();
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx,
                    dy,
                    mouseData: mouse_data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        unsafe {
            let _ = SendInput(&[input], size_of::<INPUT>() as i32);
        }
    }

    fn send_key(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) {
        let _ = sync_thread_to_input_desktop();
        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        unsafe {
            let _ = SendInput(&[input], size_of::<INPUT>() as i32);
        }
    }
}

impl Default for WindowsInputInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl InputInjector for WindowsInputInjector {
    fn mouse_move(&mut self, x_norm: f32, y_norm: f32) -> Result<()> {
        let mon = self
            .active_monitor
            .lock()
            .map(|g| *g)
            .unwrap_or(MonitorRect {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            });
        let (vx, vy, vw, vh) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        if vw > 0 && vh > 0 {
            let virtual_desk = MonitorRect {
                left: vx,
                top: vy,
                right: vx + vw,
                bottom: vy + vh,
            };
            let (dx, dy) = monitor_norm_to_virtual_abs(x_norm, y_norm, mon, virtual_desk);
            Self::send_mouse(
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                dx,
                dy,
                0,
            );
        } else {
            let dx = norm_to_win32_abs(x_norm);
            let dy = norm_to_win32_abs(y_norm);
            Self::send_mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, dx, dy, 0);
        }
        Ok(())
    }

    fn mouse_button(&mut self, button: MouseButton, down: bool) -> Result<()> {
        let (flags, data) = match (button, down) {
            (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, XBUTTON1_DATA),
            (MouseButton::Back, false) => (MOUSEEVENTF_XUP, XBUTTON1_DATA),
            (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, XBUTTON2_DATA),
            (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, XBUTTON2_DATA),
        };
        Self::send_mouse(flags, 0, 0, data);
        Ok(())
    }

    fn mouse_wheel(&mut self, dx: f32, dy: f32) -> Result<()> {
        if dy.abs() > f32::EPSILON {
            let delta = (dy * WHEEL_DELTA).round() as i32;
            Self::send_mouse(MOUSEEVENTF_WHEEL, 0, 0, delta as u32);
        }
        if dx.abs() > f32::EPSILON {
            let delta = (dx * WHEEL_DELTA).round() as i32;
            Self::send_mouse(MOUSEEVENTF_HWHEEL, 0, 0, delta as u32);
        }
        Ok(())
    }

    fn key_event(&mut self, code: UnifiedKeyCode, down: bool) -> Result<()> {
        let (vk, is_extended) = code.to_windows_vk();
        let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) as u16 };
        let mut flags = KEYBD_EVENT_FLAGS(0);
        if is_extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        Self::send_key(vk, scan, flags);
        Ok(())
    }

    fn text_input(&mut self, text: &str) -> Result<()> {
        for unit in text.encode_utf16() {
            Self::send_key(0, unit, KEYEVENTF_UNICODE);
            Self::send_key(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP);
        }
        Ok(())
    }

    fn send_ctrl_alt_del(&mut self) -> Result<()> {
        // Prefer asking the Session-0 LocalSystem service to call SendSAS(FALSE);
        // fall back to calling locally if running directly as LocalSystem.
        if windows_service::request_service_send_sas().is_ok() {
            return Ok(());
        }
        invoke_send_sas_local()
    }
}
