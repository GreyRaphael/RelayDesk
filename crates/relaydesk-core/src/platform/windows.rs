#![cfg(target_os = "windows")]

use crate::capture::{CursorShapeData, CursorUpdate, ScreenCapturer};
use crate::codec::BgraFrame;
use crate::input::{
    HeldWindowsModifiers, InputInjector, WindowsSystemShortcut, classify_windows_shortcut,
    stale_modifier_vks_for_chord,
};
use crate::platform::{
    MonitorRect, convert_dxgi_pointer_to_bgra, monitor_norm_to_virtual_abs, norm_to_win32_abs,
    windows_service, windows_vdd,
};
use anyhow::{Context, Result};
use relaydesk_proto::{DisplayInfo, DisplayResolution, MouseButton, UnifiedKeyCode};
use std::cell::Cell;
use std::collections::BTreeSet;
use std::mem::size_of;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_SUCCESS, FreeLibrary, GetLastError, HANDLE, HMODULE, LPARAM, RECT, WPARAM,
};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, IDXGIAdapter, IDXGIDevice, IDXGIOutput, IDXGIOutput1,
    IDXGIOutputDuplication,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CDS_TEST, CDS_TYPE,
    CDS_UPDATEREGISTRY, ChangeDisplaySettingsExW, ChangeDisplaySettingsW, CreateCompatibleDC,
    CreateDIBSection, DEVMODEW, DIB_RGB_COLORS, DISP_CHANGE, DISP_CHANGE_BADDUALVIEW,
    DISP_CHANGE_BADFLAGS, DISP_CHANGE_BADMODE, DISP_CHANGE_BADPARAM, DISP_CHANGE_FAILED,
    DISP_CHANGE_NOTUPDATED, DISP_CHANGE_RESTART, DISP_CHANGE_SUCCESSFUL,
    DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICE_PRIMARY_DEVICE, DISPLAY_DEVICEW,
    DM_BITSPERPEL, DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, DeleteDC, DeleteObject,
    EDS_RAWMODE, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_MODE, EnumDisplayDevicesW,
    EnumDisplayMonitors, EnumDisplaySettingsExW, EnumDisplaySettingsW, GdiFlush, GetDC,
    GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITORINFO, MONITORINFOEXW, ReleaseDC,
    SRCCOPY, SelectObject,
};
use windows::Win32::Security::{
    CheckTokenMembership, CreateWellKnownSid, DuplicateTokenEx, PSID, SecurityImpersonation,
    TOKEN_ALL_ACCESS, TokenPrimary, WinLocalSystemSid,
};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_DWORD, REG_VALUE_TYPE, RegCloseKey,
    RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_CREATEMENU,
    DESKTOP_CREATEWINDOW, DESKTOP_ENUMERATE, DESKTOP_HOOKCONTROL, DESKTOP_READOBJECTS,
    DESKTOP_SWITCHDESKTOP, DESKTOP_WRITEOBJECTS, GetThreadDesktop, GetUserObjectInformationW,
    HDESK, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, GetCurrentThreadId,
    NORMAL_PRIORITY_CLASS, PROCESS_INFORMATION, STARTF_USESHOWWINDOW, STARTUPINFOW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyboardLayout, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
    KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
    MAPVK_VK_TO_VSC, MAPVK_VK_TO_VSC_EX, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    MapVirtualKeyExW, MapVirtualKeyW, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, FindWindowW, GetCursorInfo,
    GetForegroundWindow, GetIconInfo, GetSystemMetrics, GetWindowThreadProcessId, HWND_BROADCAST,
    ICONINFO, PostMessageW, SC_MONITORPOWER, SC_TASKLIST, SM_CXSCREEN, SM_CXVIRTUALSCREEN,
    SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOWNORMAL,
    SendNotifyMessageW, WM_SYSCOMMAND,
};
use windows::core::{BOOL, Interface, PCWSTR, PWSTR, s, w};

/// Ensure the current process runs with Per-Monitor V2 DPI awareness so GDI capture,
/// monitor enumeration, and display mode queries operate in true physical pixels rather
/// than Windows DPI-virtualized coordinates.
pub fn enable_per_monitor_dpi_awareness() {
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_err() {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE);
        }
    }
}

fn utf16_z_from_fixed(buf: &[u16]) -> Vec<u16> {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    if len == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(len + 1);
    out.extend_from_slice(&buf[..len]);
    out.push(0);
    out
}

fn pcwstr_or_null(name: &[u16]) -> PCWSTR {
    if name.len() <= 1 {
        PCWSTR::null()
    } else {
        PCWSTR::from_raw(name.as_ptr())
    }
}

fn find_primary_display_device_name() -> Vec<u16> {
    let mut attached_fallback = Vec::new();
    let mut any_fallback = Vec::new();
    unsafe {
        for idx in 0u32..16 {
            let mut dd = DISPLAY_DEVICEW {
                cb: size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            if !EnumDisplayDevicesW(PCWSTR::null(), idx, &mut dd, 0).as_bool() {
                break;
            }
            let dev = utf16_z_from_fixed(&dd.DeviceName);
            if dev.is_empty() {
                continue;
            }
            let flags = dd.StateFlags.0;
            if (flags & DISPLAY_DEVICE_PRIMARY_DEVICE.0) != 0 {
                return dev;
            }
            if attached_fallback.is_empty() && (flags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP.0) != 0
            {
                attached_fallback = dev;
            } else if any_fallback.is_empty() {
                any_fallback = dev;
            }
        }
    }
    if !attached_fallback.is_empty() {
        attached_fallback
    } else {
        any_fallback
    }
}

fn describe_disp_change(code: DISP_CHANGE) -> &'static str {
    match code {
        DISP_CHANGE_SUCCESSFUL => "DISP_CHANGE_SUCCESSFUL",
        DISP_CHANGE_RESTART => "DISP_CHANGE_RESTART (restart required)",
        DISP_CHANGE_FAILED => "DISP_CHANGE_FAILED (display driver failed)",
        DISP_CHANGE_BADMODE => "DISP_CHANGE_BADMODE (resolution not supported by driver)",
        DISP_CHANGE_NOTUPDATED => "DISP_CHANGE_NOTUPDATED",
        DISP_CHANGE_BADFLAGS => "DISP_CHANGE_BADFLAGS",
        DISP_CHANGE_BADPARAM => "DISP_CHANGE_BADPARAM",
        DISP_CHANGE_BADDUALVIEW => "DISP_CHANGE_BADDUALVIEW",
        _ => "DISP_CHANGE_UNKNOWN",
    }
}

unsafe fn cds_test_mode(
    dev: PCWSTR,
    width: u32,
    height: u32,
    bpp: u32,
    freq: u32,
    allow_null_fallback: bool,
) -> bool {
    let bits = if bpp == 0 { 32 } else { bpp };
    if freq > 0 {
        let dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            dmBitsPerPel: bits,
            dmPelsWidth: width,
            dmPelsHeight: height,
            dmDisplayFrequency: freq,
            dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL | DM_DISPLAYFREQUENCY,
            ..Default::default()
        };
        if unsafe { ChangeDisplaySettingsExW(dev, Some(&dm), None, CDS_TEST, None) }
            == DISP_CHANGE_SUCCESSFUL
        {
            return true;
        }
    }
    // Retry with a clean DEVMODEW omitting refresh rate (many headless/virtual drivers reject
    // an explicit refresh rate or stale driver fields from EDS_RAWMODE).
    let clean = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmBitsPerPel: bits,
        dmPelsWidth: width,
        dmPelsHeight: height,
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL,
        ..Default::default()
    };
    if unsafe { ChangeDisplaySettingsExW(dev, Some(&clean), None, CDS_TEST, None) }
        == DISP_CHANGE_SUCCESSFUL
    {
        return true;
    }
    if allow_null_fallback && !dev.is_null() {
        return unsafe {
            ChangeDisplaySettingsExW(PCWSTR::null(), Some(&clean), None, CDS_TEST, None)
        } == DISP_CHANGE_SUCCESSFUL;
    }
    false
}

fn enumerate_windows_display_modes(
    device_name: &[u16],
    cur_w: u32,
    cur_h: u32,
    is_headless: bool,
    allow_null_fallback: bool,
) -> Vec<DisplayResolution> {
    let dev = pcwstr_or_null(device_name);
    let mut modes_32: BTreeSet<(u32, u32)> = BTreeSet::new();
    let mut modes_any: BTreeSet<(u32, u32)> = BTreeSet::new();

    unsafe {
        for i in 0u32..2048 {
            let mut dm = DEVMODEW {
                dmSize: size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            if !EnumDisplaySettingsW(dev, ENUM_DISPLAY_SETTINGS_MODE(i), &mut dm).as_bool() {
                break;
            }
            if dm.dmPelsWidth >= 640 && dm.dmPelsHeight >= 480 {
                if dm.dmBitsPerPel == 32 || dm.dmBitsPerPel == 0 {
                    modes_32.insert((dm.dmPelsWidth, dm.dmPelsHeight));
                }
                if dm.dmBitsPerPel >= 16 || dm.dmBitsPerPel == 0 {
                    modes_any.insert((dm.dmPelsWidth, dm.dmPelsHeight));
                }
            }
        }
    }

    let mut set = if !modes_32.is_empty() {
        modes_32
    } else {
        modes_any
    };

    // On headless Win10 hosts (no physical EDID), Windows often hides higher graphics modes
    // from standard `EnumDisplaySettingsW`. Probe `EDS_RAWMODE` and standard desktop presets,
    // verifying each candidate via `CDS_TEST` so we only advertise modes the driver accepts.
    if is_headless || set.len() <= 1 {
        let probe_raw = |target_dev: PCWSTR, out: &mut BTreeSet<(u32, u32)>| unsafe {
            for i in 0u32..2048 {
                let mut dm = DEVMODEW {
                    dmSize: size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                if !EnumDisplaySettingsExW(
                    target_dev,
                    ENUM_DISPLAY_SETTINGS_MODE(i),
                    &mut dm,
                    EDS_RAWMODE,
                )
                .as_bool()
                {
                    break;
                }
                let pair = (dm.dmPelsWidth, dm.dmPelsHeight);
                if pair.0 >= 800
                    && pair.1 >= 600
                    && pair.0 <= 3840
                    && pair.1 <= 2160
                    && (dm.dmBitsPerPel == 32 || dm.dmBitsPerPel == 0)
                    && !out.contains(&pair)
                    && cds_test_mode(
                        target_dev,
                        pair.0,
                        pair.1,
                        dm.dmBitsPerPel,
                        dm.dmDisplayFrequency,
                        allow_null_fallback,
                    )
                {
                    out.insert(pair);
                }
            }
        };
        probe_raw(dev, &mut set);
        if allow_null_fallback && !dev.is_null() && set.len() <= 1 {
            probe_raw(PCWSTR::null(), &mut set);
        }

        const STANDARD_PRESETS: &[(u32, u32)] = &[
            (2560, 1440),
            (1920, 1200),
            (1920, 1080),
            (1680, 1050),
            (1600, 900),
            (1440, 900),
            (1366, 768),
            (1280, 1024),
            (1280, 800),
            (1280, 720),
            (1024, 768),
            (800, 600),
        ];
        for &(pw, ph) in STANDARD_PRESETS {
            if set.contains(&(pw, ph)) {
                continue;
            }
            if unsafe { cds_test_mode(dev, pw, ph, 32, 0, allow_null_fallback) } {
                set.insert((pw, ph));
            }
        }
    }

    if cur_w > 0 && cur_h > 0 {
        set.insert((cur_w, cur_h));
    }

    let mut out: Vec<DisplayResolution> = set
        .into_iter()
        .map(|(width, height)| DisplayResolution { width, height })
        .collect();
    out.sort_by(|a, b| {
        let area_a = (a.width as u64) * (a.height as u64);
        let area_b = (b.width as u64) * (b.height as u64);
        area_b.cmp(&area_a).then_with(|| b.width.cmp(&a.width))
    });
    out
}

fn find_matching_devmode(device_name: &[u16], width: u32, height: u32) -> Option<DEVMODEW> {
    let dev = pcwstr_or_null(device_name);
    let mut best: Option<DEVMODEW> = None;

    for raw in [false, true] {
        unsafe {
            for i in 0u32..2048 {
                let mut dm = DEVMODEW {
                    dmSize: size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                let ok = if raw {
                    EnumDisplaySettingsExW(dev, ENUM_DISPLAY_SETTINGS_MODE(i), &mut dm, EDS_RAWMODE)
                        .as_bool()
                } else {
                    EnumDisplaySettingsW(dev, ENUM_DISPLAY_SETTINGS_MODE(i), &mut dm).as_bool()
                };
                if !ok {
                    break;
                }
                if dm.dmPelsWidth != width || dm.dmPelsHeight != height {
                    continue;
                }
                let better = match best {
                    None => true,
                    Some(prev) => {
                        (dm.dmBitsPerPel > prev.dmBitsPerPel)
                            || (dm.dmBitsPerPel == prev.dmBitsPerPel
                                && dm.dmDisplayFrequency > prev.dmDisplayFrequency)
                    }
                };
                if better {
                    best = Some(dm);
                }
            }
        }
        if best.is_some() {
            break;
        }
    }
    best
}

fn apply_windows_display_resolution(
    device_name: &[u16],
    width: u32,
    height: u32,
    allow_null_fallback: bool,
) -> Result<()> {
    if width < 640 || height < 480 {
        anyhow::bail!("resolution {width}x{height} is below minimum supported size (640x480)");
    }
    let dev = pcwstr_or_null(device_name);
    let mut dm = find_matching_devmode(device_name, width, height).unwrap_or_else(|| DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmBitsPerPel: 32,
        dmPelsWidth: width,
        dmPelsHeight: height,
        ..Default::default()
    });
    dm.dmSize = size_of::<DEVMODEW>() as u16;
    dm.dmPelsWidth = width;
    dm.dmPelsHeight = height;
    if dm.dmBitsPerPel == 0 {
        dm.dmBitsPerPel = 32;
    }
    dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL;
    if dm.dmDisplayFrequency > 0 {
        dm.dmFields |= DM_DISPLAYFREQUENCY;
    }

    let clean = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        dmBitsPerPel: dm.dmBitsPerPel,
        dmPelsWidth: width,
        dmPelsHeight: height,
        dmFields: DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL,
        ..Default::default()
    };

    unsafe {
        let mut res = ChangeDisplaySettingsExW(dev, Some(&dm), None, CDS_TYPE(0), None);
        if res != DISP_CHANGE_SUCCESSFUL {
            // Some drivers reject an explicit refresh rate or stale EDS_RAWMODE fields;
            // retry with a clean width/height/bpp DEVMODEW.
            res = ChangeDisplaySettingsExW(dev, Some(&clean), None, CDS_TYPE(0), None);
        }
        if res != DISP_CHANGE_SUCCESSFUL {
            res = ChangeDisplaySettingsExW(dev, Some(&clean), None, CDS_UPDATEREGISTRY, None);
        }
        if res != DISP_CHANGE_SUCCESSFUL && allow_null_fallback && !dev.is_null() {
            let fallback = ChangeDisplaySettingsW(Some(&clean), CDS_TYPE(0));
            if fallback == DISP_CHANGE_SUCCESSFUL {
                res = fallback;
            }
        }
        if res != DISP_CHANGE_SUCCESSFUL {
            anyhow::bail!(
                "failed to switch Windows display to {width}x{height}: {}",
                describe_disp_change(res)
            );
        }
    }
    Ok(())
}

const XBUTTON1_DATA: u32 = 0x0001;
const XBUTTON2_DATA: u32 = 0x0002;
const WHEEL_DELTA: f32 = 120.0;
/// Short wait before seeding a static active DXGI display (initial connect or secondary monitor
/// switch) with a one-shot GDI snapshot while keeping DXGI live for subsequent updates. Sized
/// slightly below the initial 20 ms `AcquireNextFrame` timeout so a single timeout immediately
/// yields the static seed frame without paying a second wait cycle.
const DXGI_STATIC_SEED_GRACE: Duration = Duration::from_millis(16);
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

fn enumerate_gdi_displays() -> Vec<(DisplayInfo, MonitorRect, Vec<u16>)> {
    unsafe extern "system" fn enum_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rc: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let out = unsafe { &mut *(data.0 as *mut Vec<(DisplayInfo, MonitorRect, Vec<u16>)>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut MONITORINFO).as_bool() } {
            let r = info.monitorInfo.rcMonitor;
            let w = (r.right - r.left).max(1) as u32;
            let h = (r.bottom - r.top).max(1) as u32;
            let idx = out.len() as u32;
            let primary = (info.monitorInfo.dwFlags & 1) != 0 || (r.left == 0 && r.top == 0);
            let dev_name = utf16_z_from_fixed(&info.szDevice);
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
                dev_name,
            ));
        }
        BOOL(1)
    }

    let mut list: Vec<(DisplayInfo, MonitorRect, Vec<u16>)> = Vec::new();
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

    // Fallback to active display mode / virtual screen / primary metrics when no monitor handle is enumerated.
    let dev_name = find_primary_display_device_name();
    let (left, top, w, h) = unsafe {
        let mut cur_dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        if EnumDisplaySettingsW(pcwstr_or_null(&dev_name), ENUM_CURRENT_SETTINGS, &mut cur_dm)
            .as_bool()
            && cur_dm.dmPelsWidth > 0
            && cur_dm.dmPelsHeight > 0
        {
            (0, 0, cur_dm.dmPelsWidth, cur_dm.dmPelsHeight)
        } else {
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
        dev_name,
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
    const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
    let fallback_access = DESKTOP_ACCESS_FLAGS(
        DESKTOP_CREATEMENU.0
            | DESKTOP_CREATEWINDOW.0
            | DESKTOP_ENUMERATE.0
            | DESKTOP_HOOKCONTROL.0
            | DESKTOP_WRITEOBJECTS.0
            | DESKTOP_READOBJECTS.0
            | DESKTOP_SWITCHDESKTOP.0,
    );
    unsafe {
        let input = match OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(MAXIMUM_ALLOWED),
        )
        .or_else(|_| OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, fallback_access))
        {
            Ok(h) => h,
            Err(_) => return false,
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

/// Check whether `OpenInputDesktop` is currently denied (classic sign that Windows switched
/// to the `Winlogon` lock screen or UAC secure desktop while the host is running without
/// `LocalSystem` privileges).
fn is_input_desktop_inaccessible() -> bool {
    const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
    unsafe {
        match OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(MAXIMUM_ALLOWED),
        ) {
            Ok(h) => {
                let _ = CloseDesktop(h);
                false
            }
            Err(_) => true,
        }
    }
}

/// Invoke Win32 `SendSAS(FALSE)` locally via `sas.dll` (must run as `LocalSystem` service).
/// Temporarily enables `SoftwareSASGeneration = 1` if policy disables it, then restores it.
pub fn invoke_send_sas_local() -> Result<()> {
    type SendSasFn = unsafe extern "system" fn(as_user: BOOL);

    struct LoadedLibraryGuard(HMODULE);
    impl Drop for LoadedLibraryGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = FreeLibrary(self.0);
            }
        }
    }

    unsafe {
        let module = LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .context("LoadLibraryExW(sas.dll, LOAD_LIBRARY_SEARCH_SYSTEM32) failed")?;
        let _lib_guard = LoadedLibraryGuard(module);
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

const MAX_TRACKED_DXGI_OUTPUTS: usize = 16;
static ACTIVE_DXGI_OUTPUTS: [AtomicUsize; MAX_TRACKED_DXGI_OUTPUTS] =
    [const { AtomicUsize::new(0) }; MAX_TRACKED_DXGI_OUTPUTS];

struct DxgiDuplicationLease {
    output_index: usize,
}

impl DxgiDuplicationLease {
    fn acquire(output_index: u32) -> Self {
        let idx = output_index as usize;
        if let Some(slot) = ACTIVE_DXGI_OUTPUTS.get(idx) {
            slot.fetch_add(1, Ordering::AcqRel);
        }
        Self { output_index: idx }
    }
}

impl Drop for DxgiDuplicationLease {
    fn drop(&mut self) {
        if let Some(slot) = ACTIVE_DXGI_OUTPUTS.get(self.output_index) {
            slot.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

fn is_dxgi_output_held_in_process(output_index: u32) -> bool {
    ACTIVE_DXGI_OUTPUTS
        .get(output_index as usize)
        .is_some_and(|slot| slot.load(Ordering::Acquire) > 0)
}

struct DuplicationState {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    staging: ID3D11Texture2D,
    width: u32,
    height: u32,
    rect: MonitorRect,
    displays: Vec<DisplayInfo>,
    device_names: Vec<Vec<u16>>,
    active_index: u32,
    // Keep last: Rust drops struct fields in declaration order so `duplication` is released
    // before decrementing `ACTIVE_DXGI_OUTPUTS`.
    _lease: DxgiDuplicationLease,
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
pub const NO_ATTACHED_OUTPUTS_ERR: &str = "no attached display output found";

pub struct WindowsDxgiCapturer {
    state: Option<DuplicationState>,
    gdi: Option<GdiCaptureSurface>,
    gdi_fallback_active: bool,
    last_gdi_frame: Vec<u8>,
    last_dims: (u32, u32),
    active_rect: MonitorRect,
    displays: Vec<DisplayInfo>,
    display_device_names: Vec<Vec<u16>>,
    active_index: u32,
    shared_monitor: ActiveMonitorShared,
    captured_first_frame: bool,
    seeded_static_dxgi_frame: bool,
    dxgi_wait_started_at: Instant,
    last_dxgi_reprobe_at: Option<Instant>,
    awake_applied_on_thread: bool,
    vdd_lease: Option<windows_vdd::AutoVddLease>,
    tried_auto_vdd: bool,
    pointer_buf: Vec<u8>,
    cursor_updates: Vec<CursorUpdate>,
    recycled_bgra: Option<Vec<u8>>,
}

// DXGI/D3D11/GDI handles are used exclusively on the dedicated capture OS thread.
unsafe impl Send for WindowsDxgiCapturer {}

impl Drop for WindowsDxgiCapturer {
    fn drop(&mut self) {
        self.vdd_lease = None;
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
        enable_per_monitor_dpi_awareness();
        let _ = sync_thread_to_input_desktop();
        wake_windows_display();
        let now = Instant::now();

        let mut vdd_lease = None;
        let mut tried_auto_vdd = false;
        // Keep DXGI capture on its own dedicated (cached) D3D11 device so `CopyResource` +
        // synchronous `Map(D3D11_MAP_READ)` never contend on `IMFDXGIDeviceManager` with the
        // async Media Foundation H.264 encoder, while avoiding ~120ms cold device creation.
        let mut init_res = if is_dxgi_output_held_in_process(0) {
            Err(anyhow::anyhow!(
                "DXGI output 0 already held by another active session in this process"
            ))
        } else {
            init_duplication(0, None)
        };
        // Only auto-plug a virtual monitor when DXGI confirms zero attached outputs — never
        // on lock-screen `E_ACCESSDENIED` or RDP `DXGI_ERROR_UNSUPPORTED`.
        if init_res
            .as_ref()
            .is_err_and(|e| e.to_string().contains(NO_ATTACHED_OUTPUTS_ERR))
            && windows_vdd::is_vdd_driver_installed()
        {
            tried_auto_vdd = true;
            info!("no physical display detected on Windows host; auto-plugging virtual monitor");
            match windows_vdd::AutoVddLease::acquire() {
                Ok(Some(lease)) => {
                    vdd_lease = Some(lease);
                    for _ in 0..25 {
                        std::thread::sleep(Duration::from_millis(120));
                        init_res = init_duplication(0, None);
                        if init_res.is_ok() {
                            break;
                        }
                    }
                }
                Ok(None) => {}
                Err(vdd_err) => {
                    warn!(error = %vdd_err, "failed to auto-plug virtual monitor");
                }
            }
        }

        if vdd_lease.is_none() {
            vdd_lease = windows_vdd::AutoVddLease::attach_if_active();
        }

        match init_res {
            Ok(state) => {
                let last_dims = (state.width, state.height);
                let active_rect = state.rect;
                let displays = state.displays.clone();
                let display_device_names = state.device_names.clone();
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
                    display_device_names,
                    active_index,
                    shared_monitor,
                    captured_first_frame: false,
                    seeded_static_dxgi_frame: false,
                    dxgi_wait_started_at: now,
                    last_dxgi_reprobe_at: Some(now),
                    awake_applied_on_thread: false,
                    vdd_lease,
                    tried_auto_vdd,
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
                    gdi_list.iter().map(|(d, _, _)| d.clone()).collect();
                let display_device_names: Vec<Vec<u16>> =
                    gdi_list.iter().map(|(_, _, n)| n.clone()).collect();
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
                    display_device_names,
                    active_index: 0,
                    shared_monitor,
                    captured_first_frame: false,
                    seeded_static_dxgi_frame: false,
                    dxgi_wait_started_at: now,
                    last_dxgi_reprobe_at: Some(now),
                    awake_applied_on_thread: false,
                    vdd_lease,
                    tried_auto_vdd,
                    pointer_buf: Vec::new(),
                    cursor_updates: Vec::new(),
                    recycled_bgra: None,
                })
            }
        }
    }

    fn active_device_name(&self) -> &[u16] {
        self.display_device_names
            .get(self.active_index as usize)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn refresh_gdi_displays(&mut self) {
        let gdi_list = enumerate_gdi_displays();
        let clamped = (self.active_index as usize).min(gdi_list.len().saturating_sub(1));
        self.displays = gdi_list.iter().map(|(d, _, _)| d.clone()).collect();
        self.display_device_names = gdi_list.iter().map(|(_, _, n)| n.clone()).collect();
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
        self.try_ensure_dxgi_with_device(None)
    }

    fn try_ensure_dxgi_with_device(
        &mut self,
        existing_device: Option<(ID3D11Device, ID3D11DeviceContext)>,
    ) -> bool {
        if self.state.is_some() {
            return true;
        }
        if self.gdi_fallback_active
            && (is_dxgi_output_held_in_process(self.active_index)
                || self
                    .last_dxgi_reprobe_at
                    .is_some_and(|t| t.elapsed() < DXGI_REPROBE_INTERVAL))
        {
            return false;
        }
        self.last_dxgi_reprobe_at = Some(Instant::now());
        let _ = sync_thread_to_input_desktop();
        match init_duplication(self.active_index, existing_device) {
            Ok(rebuilt) => {
                self.last_dims = (rebuilt.width, rebuilt.height);
                self.active_rect = rebuilt.rect;
                self.displays = rebuilt.displays.clone();
                self.display_device_names = rebuilt.device_names.clone();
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
            // Headless Win10 sometimes exposes a 640x480/800x600 Basic Display pseudo-output
            // that lets DXGI initialize briefly before falling back to GDI; try auto-VDD once.
            if !self.tried_auto_vdd
                && self.vdd_lease.is_none()
                && self.displays.len() <= 1
                && self.last_dims.0 <= 800
                && self.last_dims.1 <= 600
                && windows_vdd::is_vdd_driver_installed()
            {
                self.tried_auto_vdd = true;
                match windows_vdd::AutoVddLease::acquire() {
                    Ok(Some(lease)) => {
                        info!("auto-plugged virtual monitor after headless low-res GDI fallback");
                        self.vdd_lease = Some(lease);
                        self.last_dxgi_reprobe_at =
                            Instant::now().checked_sub(DXGI_REPROBE_INTERVAL);
                    }
                    Ok(None) => {}
                    Err(e) => warn!(error = %e, "failed to auto-plug virtual monitor on GDI fallback"),
                }
            }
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

    /// Capture a single GDI snapshot of the active DXGI monitor rectangle without activating
    /// GDI fallback mode, so a completely static primary or secondary display emits its first
    /// frame immediately while DXGI stays live for all subsequent updates.
    fn capture_gdi_oneshot(&mut self) -> Result<Option<BgraFrame>> {
        let w = self.active_rect.width().max(1) as u32;
        let h = self.active_rect.height().max(1) as u32;
        if (w, h) != self.last_dims {
            return Ok(None);
        }
        let need_new = self
            .gdi
            .as_ref()
            .is_none_or(|g| g.width != w || g.height != h);
        if need_new {
            self.gdi = Some(GdiCaptureSurface::create(w, h)?);
            self.last_gdi_frame.clear();
        }
        let surface = self.gdi.as_mut().context("GDI capture surface missing")?;
        let frame = surface.capture_rect(self.active_rect, &mut self.recycled_bgra)?;
        // Mark the one-shot seed as emitted WITHOUT setting `captured_first_frame = true`, so a
        // >800x600 headless display where DXGI never produces real frames still transitions into
        // continuous GDI fallback once `DXGI_FIRST_FRAME_GRACE` expires instead of freezing.
        self.seeded_static_dxgi_frame = true;
        Ok(Some(frame))
    }
}

/// Dedicated cached D3D11 device exclusively for DXGI Desktop Duplication.
/// Kept completely separate from Media Foundation's `ID3D11Device` / `IMFDXGIDeviceManager` so
/// synchronous DXGI `CopyResource` + `Map(READ)` never contends with async HW H.264 encoding,
/// while eliminating ~120ms `D3D11CreateDevice` cold-start cost on connect and reconnect.
struct CachedDxgiD3d11 {
    // Drop immediate context before parent device.
    context: ID3D11DeviceContext,
    device: ID3D11Device,
}

// SAFETY: The cached DXGI device enables `ID3D11Multithread::SetMultithreadProtected(true)` and
// is synchronized through `DXGI_D3D11_CACHE`; TDR / device removal triggers automatic rebuild.
unsafe impl Send for CachedDxgiD3d11 {}

static DXGI_CACHE_ACTIVE: AtomicBool = AtomicBool::new(false);
static DXGI_D3D11_INIT_LOCK: Mutex<()> = Mutex::new(());
static DXGI_D3D11_CACHE: Mutex<Option<CachedDxgiD3d11>> = Mutex::new(None);

#[inline]
fn is_dxgi_d3d11_healthy(device: &ID3D11Device) -> bool {
    unsafe { device.GetDeviceRemovedReason().is_ok() }
}

fn store_cached_dxgi_d3d11(device: &ID3D11Device, context: &ID3D11DeviceContext) {
    if !DXGI_CACHE_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let old = {
        let mut cache = DXGI_D3D11_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if DXGI_CACHE_ACTIVE.load(Ordering::Acquire) {
            cache.replace(CachedDxgiD3d11 {
                context: context.clone(),
                device: device.clone(),
            })
        } else {
            None
        }
    };
    drop(old);
}

fn invalidate_dxgi_d3d11_cache() {
    let old = {
        let mut cache = DXGI_D3D11_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.take()
    };
    drop(old);
}

fn acquire_cached_dxgi_d3d11() -> Option<(ID3D11Device, ID3D11DeviceContext)> {
    if !DXGI_CACHE_ACTIVE.load(Ordering::Acquire) {
        return None;
    }

    let stale = {
        let mut cache = DXGI_D3D11_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = &*cache {
            if is_dxgi_d3d11_healthy(&cached.device) {
                return Some((cached.device.clone(), cached.context.clone()));
            }
            debug!("cached DXGI capture D3D11 device was removed (TDR/resume); rebuilding");
            cache.take()
        } else {
            None
        }
    };
    drop(stale);

    let _init_guard = DXGI_D3D11_INIT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    {
        let cache = DXGI_D3D11_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(cached) = &*cache
            && is_dxgi_d3d11_healthy(&cached.device)
        {
            return Some((cached.device.clone(), cached.context.clone()));
        }
    }

    let (device, context) = create_d3d11_device().ok()?;
    store_cached_dxgi_d3d11(&device, &context);
    debug!("prewarmed dedicated DXGI capture D3D11 device");
    Some((device, context))
}

/// Pre-warm the host's dedicated DXGI capture D3D11 device while idle.
pub(crate) fn prewarm_dxgi_capture_cache() {
    DXGI_CACHE_ACTIVE.store(true, Ordering::Release);
    replenish_dxgi_capture_cache();
}

/// Ensure the dedicated DXGI capture D3D11 device is warm and healthy while the host is active.
pub(crate) fn replenish_dxgi_capture_cache() {
    if !DXGI_CACHE_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let _ = acquire_cached_dxgi_d3d11();
}

/// Release the cached DXGI capture D3D11 device when the host stops.
pub(crate) fn clear_dxgi_capture_cache() {
    DXGI_CACHE_ACTIVE.store(false, Ordering::Release);
    invalidate_dxgi_d3d11_cache();
}

fn create_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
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
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        Ok((device, context))
    }
}

fn open_duplication_on_device(
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    requested_index: u32,
) -> Result<DuplicationState> {
    unsafe {
        let dxgi_device: IDXGIDevice = device.cast().context("cast IDXGIDevice failed")?;
        let adapter: IDXGIAdapter = dxgi_device
            .GetAdapter()
            .context("IDXGIDevice::GetAdapter failed")?;

        let mut outputs: Vec<(IDXGIOutput, DisplayInfo, MonitorRect, Vec<u16>)> = Vec::new();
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
            let dev_name = utf16_z_from_fixed(&desc.DeviceName);
            outputs.push((output, display, rect, dev_name));
        }

        if outputs.is_empty() {
            anyhow::bail!("{NO_ATTACHED_OUTPUTS_ERR}");
        }

        let active_index = (requested_index as usize).min(outputs.len() - 1) as u32;
        let displays: Vec<DisplayInfo> = outputs.iter().map(|(_, d, _, _)| d.clone()).collect();
        let device_names: Vec<Vec<u16>> = outputs.iter().map(|(_, _, _, n)| n.clone()).collect();
        let (selected_output, _, selected_rect, _) = outputs.swap_remove(active_index as usize);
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
            device,
            context,
            duplication,
            staging,
            width,
            height,
            rect: selected_rect,
            displays,
            device_names,
            active_index,
            _lease: DxgiDuplicationLease::acquire(active_index),
        })
    }
}

fn init_duplication(
    requested_index: u32,
    existing_device: Option<(ID3D11Device, ID3D11DeviceContext)>,
) -> Result<DuplicationState> {
    let candidate = existing_device.or_else(acquire_cached_dxgi_d3d11);
    if let Some((device, context)) = candidate {
        match open_duplication_on_device(device.clone(), context, requested_index) {
            Ok(state) => return Ok(state),
            Err(e) => {
                if !is_dxgi_d3d11_healthy(&device) {
                    invalidate_dxgi_d3d11_cache();
                }
                debug!(
                    requested_index,
                    error = %e,
                    "DXGI device reuse failed (multi-GPU/desktop switch/TDR); creating fresh D3D11 device"
                );
            }
        }
    }
    let (device, context) = create_d3d11_device()?;
    let state = open_duplication_on_device(device, context, requested_index)?;
    store_cached_dxgi_d3d11(&state.device, &state.context);
    Ok(state)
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
            // Release old output duplication and staging texture first, then reuse the
            // D3D11 device across same-adapter monitor switches to cut switch latency.
            let prev_dev = self.state.take().map(|old| {
                drop(old.duplication);
                drop(old.staging);
                (old.device, old.context)
            });
            self.captured_first_frame = false;
            self.seeded_static_dxgi_frame = false;
            self.last_gdi_frame.clear();
            self.dxgi_wait_started_at = Instant::now();
            self.last_dxgi_reprobe_at = Instant::now().checked_sub(DXGI_REPROBE_INTERVAL);
            if !self.try_ensure_dxgi_with_device(prev_dev) {
                self.refresh_gdi_displays();
            }
        }
        Ok(())
    }

    fn is_headless(&self) -> bool {
        self.gdi_fallback_active
    }

    fn available_resolutions(&self) -> Vec<DisplayResolution> {
        let (w, h) = self.last_dims;
        let allow_null_fallback = self.gdi_fallback_active && self.displays.len() <= 1;
        enumerate_windows_display_modes(
            self.active_device_name(),
            w,
            h,
            self.gdi_fallback_active,
            allow_null_fallback,
        )
    }

    fn set_resolution(&mut self, width: u32, height: u32) -> Result<()> {
        let _ = sync_thread_to_input_desktop();
        let dev = self.active_device_name().to_vec();
        let allow_null_fallback = self.gdi_fallback_active && self.displays.len() <= 1;
        apply_windows_display_resolution(&dev, width, height, allow_null_fallback)?;

        // Give DWM/GDI a brief moment to commit the new desktop geometry before re-initializing.
        std::thread::sleep(Duration::from_millis(60));
        self.state = None;
        self.gdi = None;
        self.captured_first_frame = false;
        self.seeded_static_dxgi_frame = false;
        self.last_gdi_frame.clear();
        self.dxgi_wait_started_at = Instant::now();
        self.last_dxgi_reprobe_at = Instant::now().checked_sub(DXGI_REPROBE_INTERVAL);
        if !self.try_ensure_dxgi() {
            self.refresh_gdi_displays();
        }
        info!(
            requested_w = width,
            requested_h = height,
            actual_w = self.last_dims.0,
            actual_h = self.last_dims.1,
            "Windows display resolution changed"
        );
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
            self.seeded_static_dxgi_frame = false;
            self.last_gdi_frame.clear();
            self.dxgi_wait_started_at = Instant::now();
            self.last_dxgi_reprobe_at = Instant::now().checked_sub(DXGI_REPROBE_INTERVAL);
        }

        let has_dxgi = self.try_ensure_dxgi();
        if has_dxgi {
            // Borrow disjoint fields cleanly so cursor buffers and state can be mutated together.
            let mut access_lost = false;
            let mut dxgi_error = false;
            let mut got_dxgi_frame: Option<BgraFrame> = None;
            let gdi_active = self.gdi_fallback_active;
            let acquire_timeout_ms = if gdi_active {
                0
            } else if !self.captured_first_frame {
                20
            } else {
                33
            };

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

                                        let copy_mapped = (|| -> Result<BgraFrame> {
                                            let width = state_w as usize;
                                            let height = state_h as usize;
                                            if width == 0 || height == 0 {
                                                anyhow::bail!(
                                                    "DXGI staging frame has zero dimension ({state_w}x{state_h})"
                                                );
                                            }
                                            let row_bytes = width
                                                .checked_mul(4)
                                                .context("DXGI frame row_bytes overflow")?;
                                            let total_bytes = row_bytes
                                                .checked_mul(height)
                                                .context("DXGI frame total_bytes overflow")?;
                                            if mapped.pData.is_null() {
                                                anyhow::bail!("D3D11 Map returned null pData");
                                            }
                                            let pitch = mapped.RowPitch as usize;
                                            if pitch < row_bytes {
                                                anyhow::bail!(
                                                    "D3D11 Map returned invalid RowPitch ({pitch} < row_bytes {row_bytes})"
                                                );
                                            }
                                            let _ = (height - 1)
                                                .checked_mul(pitch)
                                                .and_then(|v| v.checked_add(row_bytes))
                                                .context("DXGI mapped span overflow")?;

                                            let mut bgra = recycled_bgra.take().unwrap_or_default();
                                            if bgra.len() != total_bytes {
                                                bgra.resize(total_bytes, 0);
                                            }

                                            let src_base = mapped.pData as *const u8;
                                            if pitch == row_bytes {
                                                let src_all = std::slice::from_raw_parts(
                                                    src_base,
                                                    total_bytes,
                                                );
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

                                            Ok(BgraFrame {
                                                width: state_w,
                                                height: state_h,
                                                stride: row_bytes,
                                                data: bgra,
                                            })
                                        })();
                                        state.context.Unmap(&state.staging, 0);
                                        copy_mapped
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
                self.seeded_static_dxgi_frame = false;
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

        // Fast-path first frame on a static healthy DXGI display (initial connect or secondary
        // monitor switch): seed one GDI snapshot after a short wait WITHOUT switching the session
        // into GDI fallback mode. Keep headless low-res Basic Display on the fallback path so
        // auto-VDD can still trigger.
        let maybe_headless_basic =
            self.displays.len() <= 1 && self.last_dims.0 <= 800 && self.last_dims.1 <= 600;
        if self.state.is_some()
            && !self.gdi_fallback_active
            && !self.captured_first_frame
            && !self.seeded_static_dxgi_frame
            && !maybe_headless_basic
            && self.dxgi_wait_started_at.elapsed() >= DXGI_STATIC_SEED_GRACE
            && let Ok(Some(seed)) = self.capture_gdi_oneshot()
        {
            return Ok(Some(seed));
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

/// Returns `true` when the current process runs under `NT AUTHORITY\SYSTEM`
/// (e.g. `RelayDeskService` or its Session-1 SYSTEM worker). Cached for process lifetime.
fn is_running_as_local_system() -> bool {
    static IS_SYSTEM: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *IS_SYSTEM.get_or_init(|| unsafe {
        let mut sid_buf = [0u8; 68]; // SECURITY_MAX_SID_SIZE
        let mut sid_len = sid_buf.len() as u32;
        let psid = PSID(sid_buf.as_mut_ptr() as *mut std::ffi::c_void);
        if CreateWellKnownSid(WinLocalSystemSid, None, Some(psid), &mut sid_len).is_err() {
            return false;
        }
        let mut is_member = BOOL(0);
        CheckTokenMembership(None, psid, &mut is_member).is_ok() && is_member.as_bool()
    })
}

/// Resolve `(vk, hardware_scancode, is_extended)` for Windows `SendInput`.
/// Uses the active foreground thread's keyboard layout with `MAPVK_VK_TO_VSC_EX`
/// and falls back to the deterministic IBM Set-1 hardware scan code table so
/// left/right modifiers (`VK_LCONTROL`, `VK_LMENU`, `VK_LWIN`) never get scan code `0`
/// and `PrintScreen` (`VK_SNAPSHOT`) always uses `0x37` (`E0 37`) rather than `0x54` (SysRq).
fn resolve_vk_and_scan(code: UnifiedKeyCode) -> (u16, u16, bool) {
    let (vk, mut is_extended) = code.to_windows_vk();
    let fallback_scan = code.to_windows_scancode();
    if code == UnifiedKeyCode::PrintScreen {
        return (vk, fallback_scan, true);
    }

    let raw = unsafe {
        let fg = GetForegroundWindow();
        let tid = if !fg.is_invalid() {
            GetWindowThreadProcessId(fg, None)
        } else {
            0
        };
        let hkl = GetKeyboardLayout(tid);
        let hkl_opt = (!hkl.is_invalid()).then_some(hkl);
        let mapped = MapVirtualKeyExW(vk as u32, MAPVK_VK_TO_VSC_EX, hkl_opt);
        if mapped != 0 {
            mapped
        } else {
            MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC)
        }
    };

    let prefix = raw >> 8;
    if prefix == 0xE0 || prefix == 0xE1 {
        is_extended = true;
    }
    let low = (raw & 0xFF) as u16;
    let scan = if low != 0 { low } else { fallback_scan };
    (vk, scan, is_extended)
}

fn make_keyboard_input(vk: u16, scan: u16, is_extended: bool, down: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if is_extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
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
    }
}

fn send_input_batch(inputs: &[INPUT]) -> Result<()> {
    if inputs.is_empty() {
        return Ok(());
    }
    let _ = sync_thread_to_input_desktop();
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent == 0 {
        let err = unsafe { GetLastError().0 };
        let secure_desk = is_input_desktop_inaccessible();
        warn!(
            win32_err = err,
            secure_desk,
            count = inputs.len(),
            "SendInput returned 0 (blocked by UIPI or secure desktop restriction)"
        );
        if secure_desk {
            anyhow::bail!(
                "被控端处于锁屏或 UAC 安全桌面，普通权限无法注入键鼠；请在 Win10 被控端「设置 → 安装系统服务」后即可直接控制和解锁锁屏"
            );
        }
        anyhow::bail!(
            "被控端 Windows 拦截了键鼠输入（当前可能聚焦在管理员权限窗口或安全桌面；建议在被控端安装 RelayDesk 系统服务或以管理员身份运行）"
        );
    }
    if (sent as usize) < inputs.len() {
        warn!(
            sent,
            expected = inputs.len(),
            "SendInput injected fewer input events than requested"
        );
    }
    Ok(())
}

/// Atomically release any unrelated stuck modifier keys and press+release `keys` in a single
/// `SendInput` batch so Windows never interleaves events or traps a stuck Win/Alt/Ctrl modifier.
fn send_key_chord_atomic(keys: &[UnifiedKeyCode]) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut batch: Vec<INPUT> = Vec::with_capacity(keys.len() * 2 + 8);
    for (vk, scan, is_ext) in stale_modifier_vks_for_chord(keys) {
        let held = unsafe { (GetAsyncKeyState(vk as i32) as u16 & 0x8000) != 0 };
        if held {
            batch.push(make_keyboard_input(vk, scan, is_ext, false));
        }
    }
    for &code in keys {
        let (vk, scan, is_ext) = resolve_vk_and_scan(code);
        batch.push(make_keyboard_input(vk, scan, is_ext, true));
    }
    for &code in keys.iter().rev() {
        let (vk, scan, is_ext) = resolve_vk_and_scan(code);
        batch.push(make_keyboard_input(vk, scan, is_ext, false));
    }
    send_input_batch(&batch)
}

/// Invoke `ShellExecuteW("open", file, params)` on a short-lived STA COM thread so it works
/// reliably from Tokio worker threads without conflicting with MTA COM initialization.
fn shell_execute_in_sta(file: &str, params: Option<&str>) -> Result<()> {
    let file_owned = file.to_string();
    let params_owned = params.map(str::to_string);
    let handle = std::thread::spawn(move || unsafe {
        let com_hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let file_w: Vec<u16> = file_owned.encode_utf16().chain(std::iter::once(0)).collect();
        let params_w: Option<Vec<u16>> = params_owned
            .as_deref()
            .map(|p| p.encode_utf16().chain(std::iter::once(0)).collect());
        let params_ptr = params_w
            .as_ref()
            .map(|v| PCWSTR(v.as_ptr()))
            .unwrap_or(PCWSTR::null());
        let res = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(file_w.as_ptr()),
            params_ptr,
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        if com_hr.is_ok() {
            CoUninitialize();
        }
        let code = res.0 as isize;
        if code <= 32 {
            anyhow::bail!("ShellExecuteW({file_owned}) failed with code {code}");
        }
        Ok(())
    });
    handle
        .join()
        .map_err(|_| anyhow::anyhow!("ShellExecuteW helper thread panicked"))?
}

/// Spawn an interactive shell command under the currently logged-in console user's token.
/// Required when the host worker runs as `LocalSystem` (`RelayDeskService`) so Explorer /
/// LockWorkStation / TaskMgr execute inside the logged-in user's desktop profile.
fn spawn_in_active_user_session(cmd_line: &str, hidden: bool) -> Result<()> {
    let sid = unsafe { WTSGetActiveConsoleSessionId() };
    if sid == u32::MAX {
        anyhow::bail!("no active interactive Windows console session");
    }
    unsafe {
        let mut raw_token = HANDLE::default();
        WTSQueryUserToken(sid, &mut raw_token)
            .context("WTSQueryUserToken failed (no logged-in interactive user)")?;

        let mut primary_token = HANDLE::default();
        let dup_res = DuplicateTokenEx(
            raw_token,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary_token,
        );
        let _ = CloseHandle(raw_token);
        dup_res.context("DuplicateTokenEx failed")?;

        let mut env_block: *mut std::ffi::c_void = std::ptr::null_mut();
        let has_env = CreateEnvironmentBlock(&mut env_block, Some(primary_token), false).is_ok()
            && !env_block.is_null();

        let mut cmd_w: Vec<u16> = cmd_line.encode_utf16().chain(std::iter::once(0)).collect();
        let mut desktop_w: Vec<u16> = "winsta0\\default"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let si = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop_w.as_mut_ptr()),
            dwFlags: STARTF_USESHOWWINDOW,
            wShowWindow: if hidden { 0 } else { SW_SHOWNORMAL.0 as u16 },
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        let mut flags = if hidden {
            CREATE_NO_WINDOW
        } else {
            NORMAL_PRIORITY_CLASS
        };
        if has_env {
            flags |= CREATE_UNICODE_ENVIRONMENT;
        }
        let env_ptr = has_env.then_some(env_block as *const std::ffi::c_void);

        let launch_res = CreateProcessAsUserW(
            Some(primary_token),
            PCWSTR::null(),
            Some(PWSTR(cmd_w.as_mut_ptr())),
            None,
            None,
            false,
            flags,
            env_ptr,
            PCWSTR::null(),
            &si,
            &mut pi,
        );

        if has_env {
            let _ = DestroyEnvironmentBlock(env_block as *const std::ffi::c_void);
        }
        let _ = CloseHandle(primary_token);
        launch_res.with_context(|| format!("CreateProcessAsUserW({cmd_line}) failed"))?;
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
    }
    Ok(())
}

fn windows_system_exe(rel_path: &str) -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
    format!("{}\\{rel_path}", root.trim_end_matches('\\'))
}

fn launch_user_shell_action(exe_rel_path: &str, args: Option<&str>, hidden: bool) -> Result<()> {
    let exe_full = windows_system_exe(exe_rel_path);
    if is_running_as_local_system() {
        let cmd = match args {
            Some(a) if !a.is_empty() => format!("\"{exe_full}\" {a}"),
            _ => format!("\"{exe_full}\""),
        };
        spawn_in_active_user_session(&cmd, hidden)
    } else {
        shell_execute_in_sta(&exe_full, args)
    }
}

fn lock_windows_workstation() -> Result<()> {
    if is_running_as_local_system() {
        let rundll = windows_system_exe(r"System32\rundll32.exe");
        let cmd = format!("\"{rundll}\" user32.dll,LockWorkStation");
        if spawn_in_active_user_session(&cmd, true).is_ok() {
            return Ok(());
        }
    }
    unsafe { LockWorkStation() }.context("LockWorkStation failed")
}

fn trigger_start_menu_shell_fallback() -> Result<()> {
    unsafe {
        let hwnd = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null())
            .context("FindWindowW(Shell_TrayWnd) failed")?;
        PostMessageW(
            Some(hwnd),
            WM_SYSCOMMAND,
            WPARAM(SC_TASKLIST as usize),
            LPARAM(0),
        )
        .context("PostMessageW(SC_TASKLIST) failed")
    }
}

enum WinInputTask {
    MouseMove {
        x_norm: f32,
        y_norm: f32,
        mon: MonitorRect,
    },
    MouseRaw {
        flags: MOUSE_EVENT_FLAGS,
        dx: i32,
        dy: i32,
        mouse_data: u32,
    },
    KeyEvent {
        code: UnifiedKeyCode,
        down: bool,
    },
    KeyChord {
        keys: Vec<UnifiedKeyCode>,
    },
    TextInput {
        text: String,
    },
}

/// Dedicated windowless Win32 OS thread for `SetThreadDesktop` + `SendInput`.
/// Running on a pure OS thread (never a Tokio worker thread that might own COM or a hidden
/// message queue) ensures `SetThreadDesktop(Winlogon)` always succeeds when running as
/// `RelayDeskService` (`LocalSystem`), enabling live mouse/keyboard control on Win10 lock screen
/// and UAC prompts.
struct DedicatedWinInputWorker {
    tx: std::sync::mpsc::SyncSender<(WinInputTask, std::sync::mpsc::SyncSender<Result<()>>)>,
}

impl DedicatedWinInputWorker {
    fn spawn() -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(
            WinInputTask,
            std::sync::mpsc::SyncSender<Result<()>>,
        )>(64);
        let _ = std::thread::Builder::new()
            .name("relaydesk-win-input".into())
            .spawn(move || {
                enable_per_monitor_dpi_awareness();
                let _ = sync_thread_to_input_desktop();
                while let Ok((task, reply)) = rx.recv() {
                    let res = execute_win_input_task(task);
                    let _ = reply.send(res);
                }
            });
        Self { tx }
    }

    fn exec(&self, task: WinInputTask) -> Result<()> {
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        self.tx
            .send((task, reply_tx))
            .map_err(|_| anyhow::anyhow!("Windows input worker stopped"))?;
        reply_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("Windows input worker dropped reply"))?
    }
}

fn execute_win_input_task(task: WinInputTask) -> Result<()> {
    // Always sync this pure windowless thread to the active input desktop (`Default` or `Winlogon`)
    // BEFORE querying virtual screen metrics or calling `SendInput`.
    let _ = sync_thread_to_input_desktop();
    match task {
        WinInputTask::MouseMove {
            x_norm,
            y_norm,
            mon,
        } => {
            let (vx, vy, vw, vh) = unsafe {
                (
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                    GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    GetSystemMetrics(SM_CYVIRTUALSCREEN),
                )
            };
            let (flags, dx, dy) = if vw > 0 && vh > 0 {
                let virtual_desk = MonitorRect {
                    left: vx,
                    top: vy,
                    right: vx + vw,
                    bottom: vy + vh,
                };
                let (dx, dy) = monitor_norm_to_virtual_abs(x_norm, y_norm, mon, virtual_desk);
                (
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    dx,
                    dy,
                )
            } else {
                (
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                    norm_to_win32_abs(x_norm),
                    norm_to_win32_abs(y_norm),
                )
            };
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dy,
                        mouseData: 0,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            send_input_batch(&[input])
        }
        WinInputTask::MouseRaw {
            flags,
            dx,
            dy,
            mouse_data,
        } => {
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
            send_input_batch(&[input])
        }
        WinInputTask::KeyEvent { code, down } => {
            let (vk, scan, is_extended) = resolve_vk_and_scan(code);
            send_input_batch(&[make_keyboard_input(vk, scan, is_extended, down)])
        }
        WinInputTask::KeyChord { keys } => send_key_chord_atomic(&keys),
        WinInputTask::TextInput { text } => {
            let mut batch: Vec<INPUT> = Vec::with_capacity(text.len() * 2);
            for unit in text.encode_utf16() {
                batch.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: unit,
                            dwFlags: KEYEVENTF_UNICODE,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
                batch.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: unit,
                            dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
            }
            send_input_batch(&batch)
        }
    }
}

/// Windows input injector backed by Win32 `SendInput` on a dedicated windowless OS thread,
/// with multi-monitor virtual desktop coordinate mapping, automatic secure-desktop switching
/// (`Winlogon` / UAC), native OS shortcut handling (`LockWorkStation`, Explorer Shell CLSIDs,
/// `taskmgr.exe`), and `SendSAS`.
pub struct WindowsInputInjector {
    active_monitor: ActiveMonitorShared,
    held_mods: HeldWindowsModifiers,
    worker: DedicatedWinInputWorker,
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
        Self {
            active_monitor,
            held_mods: HeldWindowsModifiers::default(),
            worker: DedicatedWinInputWorker::spawn(),
        }
    }

    fn send_mouse(&self, flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, mouse_data: u32) -> Result<()> {
        self.worker.exec(WinInputTask::MouseRaw {
            flags,
            dx,
            dy,
            mouse_data,
        })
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
        self.worker.exec(WinInputTask::MouseMove {
            x_norm,
            y_norm,
            mon,
        })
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
        self.send_mouse(flags, 0, 0, data)
    }

    fn mouse_wheel(&mut self, dx: f32, dy: f32) -> Result<()> {
        if dy.abs() > f32::EPSILON {
            let delta = (dy * WHEEL_DELTA).round() as i32;
            self.send_mouse(MOUSEEVENTF_WHEEL, 0, 0, delta as u32)?;
        }
        if dx.abs() > f32::EPSILON {
            let delta = (dx * WHEEL_DELTA).round() as i32;
            self.send_mouse(MOUSEEVENTF_HWHEEL, 0, 0, delta as u32)?;
        }
        Ok(())
    }

    fn key_event(&mut self, code: UnifiedKeyCode, down: bool) -> Result<()> {
        let is_system = is_running_as_local_system();
        if let Some((shortcut, to_release)) = self.held_mods.on_key_event(code, down, is_system) {
            for m in to_release {
                let _ = self.worker.exec(WinInputTask::KeyEvent {
                    code: m,
                    down: false,
                });
            }
            return match shortcut {
                WindowsSystemShortcut::LockScreen => lock_windows_workstation(),
                WindowsSystemShortcut::SwitchWindows => launch_user_shell_action(
                    "explorer.exe",
                    Some("shell:::{3080F90E-D7AD-11D9-BD98-0000947B0257}"),
                    false,
                ),
                WindowsSystemShortcut::TaskManager => {
                    launch_user_shell_action(r"System32\taskmgr.exe", None, false)
                }
                _ => Ok(()),
            };
        }

        self.worker.exec(WinInputTask::KeyEvent { code, down })
    }

    fn send_key_combo(&mut self, keys: &[UnifiedKeyCode]) -> Result<()> {
        self.held_mods.clear();

        match classify_windows_shortcut(keys) {
            Some(WindowsSystemShortcut::LockScreen) => {
                info!("executing Windows LockScreen shortcut via LockWorkStation");
                lock_windows_workstation()
            }
            Some(WindowsSystemShortcut::SwitchWindows) => {
                // Windows 10 blocks SendInput(Alt+Tab) for all non-UIAccess processes; invoke
                // the official Task View / Window Switcher shell namespace CLSID instead.
                info!("executing Windows SwitchWindows shortcut via Task View shell CLSID");
                launch_user_shell_action(
                    "explorer.exe",
                    Some("shell:::{3080F90E-D7AD-11D9-BD98-0000947B0257}"),
                    false,
                )
                .or_else(|e| {
                    warn!(error = %e, "Task View shell launch failed; falling back to SendInput");
                    self.worker.exec(WinInputTask::KeyChord {
                        keys: keys.to_vec(),
                    })
                })
            }
            Some(WindowsSystemShortcut::ShowDesktop) => {
                // Shell ToggleDesktop CLSID works even when an elevated window has focus (UIPI).
                info!("executing Windows ShowDesktop shortcut via shell CLSID");
                launch_user_shell_action(
                    "explorer.exe",
                    Some("shell:::{3080F90D-D7AD-11D9-BD98-0000947B0257}"),
                    false,
                )
                .or_else(|e| {
                    warn!(error = %e, "Show Desktop shell launch failed; falling back to SendInput");
                    self.worker.exec(WinInputTask::KeyChord {
                        keys: keys.to_vec(),
                    })
                })
            }
            Some(WindowsSystemShortcut::FileExplorer) => {
                info!("executing Windows FileExplorer shortcut via explorer.exe");
                launch_user_shell_action("explorer.exe", None, false).or_else(|e| {
                    warn!(error = %e, "explorer.exe launch failed; falling back to SendInput");
                    self.worker.exec(WinInputTask::KeyChord {
                        keys: keys.to_vec(),
                    })
                })
            }
            Some(WindowsSystemShortcut::RunDialog) => {
                info!("executing Windows RunDialog shortcut via shell CLSID");
                launch_user_shell_action(
                    "explorer.exe",
                    Some("shell:::{2559a1f3-21d7-11d4-bdaf-00c04f60b9f0}"),
                    false,
                )
                .or_else(|e| {
                    warn!(error = %e, "Run dialog shell launch failed; falling back to SendInput");
                    self.worker.exec(WinInputTask::KeyChord {
                        keys: keys.to_vec(),
                    })
                })
            }
            Some(WindowsSystemShortcut::TaskManager) => {
                // Non-elevated SendInput(Ctrl+Shift+Esc) is ignored on Windows 10; launch
                // taskmgr.exe directly in standard user sessions, or use atomic SendInput
                // when running as LocalSystem.
                info!("executing Windows TaskManager shortcut");
                if is_running_as_local_system() {
                    self.worker
                        .exec(WinInputTask::KeyChord {
                            keys: keys.to_vec(),
                        })
                        .or_else(|e| {
                            warn!(error = %e, "SYSTEM SendInput(Ctrl+Shift+Esc) failed; launching taskmgr.exe");
                            launch_user_shell_action(r"System32\taskmgr.exe", None, false)
                        })
                } else {
                    launch_user_shell_action(r"System32\taskmgr.exe", None, false).or_else(|e| {
                        warn!(error = %e, "taskmgr.exe launch failed; falling back to SendInput");
                        self.worker.exec(WinInputTask::KeyChord {
                            keys: keys.to_vec(),
                        })
                    })
                }
            }
            Some(WindowsSystemShortcut::StartMenu) => {
                info!("executing Windows StartMenu shortcut");
                self.worker
                    .exec(WinInputTask::KeyChord {
                        keys: keys.to_vec(),
                    })
                    .or_else(|e| {
                        warn!(error = %e, "SendInput(Win) blocked; trying Shell_TrayWnd SC_TASKLIST fallback");
                        trigger_start_menu_shell_fallback().map_err(|_| e)
                    })
            }
            Some(WindowsSystemShortcut::PrintScreen) | None => {
                self.worker.exec(WinInputTask::KeyChord {
                    keys: keys.to_vec(),
                })
            }
        }
    }

    fn text_input(&mut self, text: &str) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        self.worker.exec(WinInputTask::TextInput {
            text: text.to_string(),
        })
    }

    fn send_ctrl_alt_del(&mut self) -> Result<()> {
        // Prefer asking the Session-0 LocalSystem service to call SendSAS(FALSE);
        // fall back to calling locally only when this process itself runs as LocalSystem.
        if windows_service::request_service_send_sas().is_ok() {
            return Ok(());
        }
        if is_running_as_local_system() {
            return invoke_send_sas_local();
        }
        anyhow::bail!(
            "Ctrl+Alt+Del 需要被控端安装并运行 RelayDesk Windows 服务（请在被控端「设置」中一键安装服务）"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dxgi_duplication_lease_tracks_active_output_and_ignores_out_of_range() {
        let test_idx = (MAX_TRACKED_DXGI_OUTPUTS - 1) as u32;
        assert!(!is_dxgi_output_held_in_process(test_idx));
        {
            let _lease_a = DxgiDuplicationLease::acquire(test_idx);
            assert!(is_dxgi_output_held_in_process(test_idx));
            {
                let _lease_b = DxgiDuplicationLease::acquire(test_idx);
                assert!(is_dxgi_output_held_in_process(test_idx));
            }
            assert!(is_dxgi_output_held_in_process(test_idx));
        }
        assert!(!is_dxgi_output_held_in_process(test_idx));

        let _oob = DxgiDuplicationLease::acquire(99);
        assert!(!is_dxgi_output_held_in_process(99));
    }
}
