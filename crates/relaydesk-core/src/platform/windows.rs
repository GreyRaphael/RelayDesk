#![cfg(target_os = "windows")]

use crate::capture::ScreenCapturer;
use crate::codec::BgraFrame;
use crate::input::InputInjector;
use crate::platform::{norm_to_win32_abs, windows_service};
use anyhow::{Context, Result};
use relaydesk_proto::{MouseButton, UnifiedKeyCode};
use std::cell::Cell;
use std::mem::size_of;
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter,
    IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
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
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, MapVirtualKeyW, SendInput, VIRTUAL_KEY,
};
use windows::core::{BOOL, Interface, s, w};

const XBUTTON1_DATA: u32 = 0x0001;
const XBUTTON2_DATA: u32 = 0x0002;
const WHEEL_DELTA: f32 = 120.0;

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
}

/// Low-latency Windows 10+ screen capturer using DXGI Desktop Duplication.
/// Automatically switches to the active input desktop (including UAC / Winlogon lock screen
/// when run by `RelayDeskService`) and reinitializes on `DXGI_ERROR_ACCESS_LOST`.
pub struct WindowsDxgiCapturer {
    state: Option<DuplicationState>,
    last_dims: (u32, u32),
}

// DXGI/D3D11 handles are used exclusively on the dedicated capture OS thread.
unsafe impl Send for WindowsDxgiCapturer {}

impl WindowsDxgiCapturer {
    pub fn new() -> Result<Self> {
        let _ = sync_thread_to_input_desktop();
        let state = init_duplication()?;
        let last_dims = (state.width, state.height);
        Ok(Self {
            state: Some(state),
            last_dims,
        })
    }

    fn ensure_state(&mut self) -> Result<&mut DuplicationState> {
        if self.state.is_none() {
            let _ = sync_thread_to_input_desktop();
            let rebuilt = init_duplication()?;
            self.last_dims = (rebuilt.width, rebuilt.height);
            self.state = Some(rebuilt);
        }
        self.state
            .as_mut()
            .context("DXGI duplication state unavailable")
    }
}

fn init_duplication() -> Result<DuplicationState> {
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
        let output = adapter
            .EnumOutputs(0)
            .context("no primary display output found")?;
        let output1: IDXGIOutput1 = output.cast().context("cast IDXGIOutput1 failed")?;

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

        info!(width, height, "DXGI Desktop Duplication initialized");
        Ok(DuplicationState {
            _device: device,
            context,
            duplication,
            staging,
            width,
            height,
        })
    }
}

impl ScreenCapturer for WindowsDxgiCapturer {
    fn dimensions(&self) -> (u32, u32) {
        self.last_dims
    }

    fn capture_frame(&mut self) -> Result<Option<BgraFrame>> {
        // Proactively detect UAC / Winlogon desktop switches and rebind DXGI.
        if sync_thread_to_input_desktop() {
            self.state = None;
        }
        let state = self.ensure_state()?;
        unsafe {
            let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut desktop_resource = None;

            match state
                .duplication
                .AcquireNextFrame(33, &mut frame_info, &mut desktop_resource)
            {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    return Ok(None);
                }
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    warn!("DXGI_ERROR_ACCESS_LOST (resolution/UAC/lock-screen switch); reinitializing");
                    self.state = None;
                    let _ = sync_thread_to_input_desktop();
                    return Ok(None);
                }
                Err(e) => {
                    return Err(e).context("AcquireNextFrame failed");
                }
            }

            let Some(resource) = desktop_resource else {
                let _ = state.duplication.ReleaseFrame();
                return Ok(None);
            };

            let copy_result = (|| -> Result<BgraFrame> {
                let frame_tex: ID3D11Texture2D =
                    resource.cast().context("cast acquired resource to Texture2D")?;
                state.context.CopyResource(&state.staging, &frame_tex);

                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                state
                    .context
                    .Map(&state.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .context("D3D11 Map staging failed")?;

                let width = state.width as usize;
                let height = state.height as usize;
                let row_bytes = width * 4;
                let pitch = mapped.RowPitch as usize;
                let mut bgra = vec![0u8; row_bytes * height];

                let src_base = mapped.pData as *const u8;
                for y in 0..height {
                    let src_row = std::slice::from_raw_parts(src_base.add(y * pitch), row_bytes);
                    bgra[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src_row);
                }

                state.context.Unmap(&state.staging, 0);

                Ok(BgraFrame {
                    width: state.width,
                    height: state.height,
                    stride: row_bytes,
                    data: bgra,
                })
            })();

            let _ = state.duplication.ReleaseFrame();
            copy_result.map(Some)
        }
    }
}

/// Windows input injector backed by Win32 `SendInput`, with automatic secure-desktop
/// switching (`Winlogon` / UAC) and `SendSAS` support via `RelayDeskService`.
pub struct WindowsInputInjector;

impl WindowsInputInjector {
    pub fn new() -> Self {
        let _ = sync_thread_to_input_desktop();
        Self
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
        let dx = norm_to_win32_abs(x_norm);
        let dy = norm_to_win32_abs(y_norm);
        // Without MOUSEEVENTF_VIRTUALDESK, 0..=65535 maps 1:1 onto the primary monitor
        // (`EnumOutputs(0)`), matching the DXGI-captured display even on multi-monitor setups.
        Self::send_mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE, dx, dy, 0);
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
