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
    KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MAPVK_VK_TO_VSC_EX, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE,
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

mod capture;
mod display;
mod input;

pub use capture::{NO_ATTACHED_OUTPUTS_ERR, WindowsDxgiCapturer};
pub(crate) use capture::{
    clear_dxgi_capture_cache, prewarm_dxgi_capture_cache, replenish_dxgi_capture_cache,
};
pub use input::WindowsInputInjector;
use display::{
    apply_windows_display_resolution, enumerate_windows_display_modes,
    find_primary_display_device_name, pcwstr_or_null, utf16_z_from_fixed,
};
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
pub(super) fn is_input_desktop_inaccessible() -> bool {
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

/// Shared active monitor rectangle updated by `WindowsDxgiCapturer` whenever the user
/// switches displays and read by `WindowsInputInjector` to map mouse coordinates accurately.
type ActiveMonitorShared = Arc<Mutex<MonitorRect>>;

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
