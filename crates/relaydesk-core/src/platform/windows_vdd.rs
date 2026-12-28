#![cfg(target_os = "windows")]

use anyhow::{Context, Result, bail};
use std::ffi::OsStr;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DI_REMOVEDEVICE_GLOBAL, DICD_GENERATE_ID, DIF_REGISTERDEVICE, DIF_REMOVE, DIGCF_ALLCLASSES,
    DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO, INSTALLFLAG_FORCE, SP_CLASSINSTALL_HEADER,
    SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W, SP_DEVINFO_DATA,
    SP_REMOVEDEVICE_PARAMS, SPDRP_HARDWAREID, SetupDiCallClassInstaller, SetupDiCreateDeviceInfoList,
    SetupDiCreateDeviceInfoW, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
    SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
    SetupDiGetDeviceRegistryPropertyW, SetupDiGetINFClassW, SetupDiSetClassInstallParamsW,
    SetupDiSetDeviceRegistryPropertyW, UpdateDriverForPlugAndPlayDevicesW,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS, GENERIC_READ, GENERIC_WRITE,
    GetLastError, HANDLE,
};
use windows::Win32::Graphics::Gdi::{
    DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, DISPLAY_DEVICEW, EnumDisplayDevicesW,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{BOOL, GUID, PCWSTR, w};

/// Amyuni USB Mobile Monitor Virtual Display (WHQL-signed Windows 10/11 IDD driver).
const AMYUNI_DEVICE_STRING: &str = "USB Mobile Monitor Virtual Display";
const AMYUNI_HARDWARE_ID: &str = "usbmmidd";
const AMYUNI_INF_REL_PATH: &str = r"usbmmidd_v2\usbmmIdd.inf";
const AMYUNI_INTERFACE_GUID: GUID = GUID::from_values(
    0xb5ffd75f,
    0xda40,
    0x4353,
    [0x8f, 0xf8, 0xb6, 0xda, 0xf6, 0xf1, 0xd8, 0xca],
);
const AMYUNI_IOCTL_PLUG_MONITOR: u32 = 2307084;
const MAX_VIRTUAL_MONITORS: usize = 4;

static AUTO_VDD_ON_HEADLESS: AtomicBool = AtomicBool::new(true);

pub fn set_auto_virtual_display(enabled: bool) {
    AUTO_VDD_ON_HEADLESS.store(enabled, Ordering::Release);
}

pub fn auto_virtual_display_enabled() -> bool {
    AUTO_VDD_ON_HEADLESS.load(Ordering::Acquire)
}

#[derive(Default)]
struct AutoVddState {
    refcount: usize,
    plugged_by_us: bool,
}

fn auto_vdd_state() -> &'static Mutex<AutoVddState> {
    static STATE: OnceLock<Mutex<AutoVddState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(AutoVddState::default()))
}

/// Process-wide reference-counted lease for an auto-plugged headless virtual monitor.
/// Ensures concurrent viewer sessions share one virtual display and never unplug it prematurely.
pub struct AutoVddLease {
    active: bool,
}

impl AutoVddLease {
    pub fn acquire() -> Result<Option<Self>> {
        if !auto_virtual_display_enabled() || !is_vdd_driver_installed() {
            return Ok(None);
        }
        let mut guard = auto_vdd_state()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.refcount > 0 {
            guard.refcount += 1;
            return Ok(Some(Self { active: true }));
        }
        if active_virtual_monitor_count() > 0 {
            return Ok(None);
        }
        plug_in_virtual_monitor()?;
        guard.refcount = 1;
        guard.plugged_by_us = true;
        Ok(Some(Self { active: true }))
    }

    /// Attach to an already-active process-wide auto-VDD lease so a second concurrent viewer
    /// session keeps the virtual monitor alive if the first session disconnects first.
    pub fn attach_if_active() -> Option<Self> {
        let mut guard = auto_vdd_state()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.refcount > 0 {
            guard.refcount += 1;
            Some(Self { active: true })
        } else {
            None
        }
    }
}

impl Drop for AutoVddLease {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let should_unplug = {
            let mut guard = auto_vdd_state()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.refcount = guard.refcount.saturating_sub(1);
            if guard.refcount == 0 && guard.plugged_by_us {
                guard.plugged_by_us = false;
                true
            } else {
                false
            }
        };
        if should_unplug {
            if let Err(e) = plug_out_virtual_monitor() {
                warn!(error = %e, "failed to unplug auto virtual monitor on last lease drop");
            }
        }
    }
}

struct DevInfoSet(HDEVINFO);

impl Drop for DevInfoSet {
    fn drop(&mut self) {
        unsafe {
            let _ = SetupDiDestroyDeviceInfoList(self.0);
        }
    }
}

fn to_wide_z(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Locate bundled `usbmmidd_v2\usbmmIdd.inf` next to the running executable.
pub fn vdd_inf_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let candidate = exe.parent()?.join(AMYUNI_INF_REL_PATH);
    candidate.is_file().then_some(candidate)
}

/// Returns `true` when the Amyuni Virtual Display Driver device interface is present and ready.
pub fn is_vdd_driver_installed() -> bool {
    unsafe { open_vdd_device_path().is_ok() }
}

/// Count currently attached Amyuni virtual displays on the Windows desktop.
pub fn active_virtual_monitor_count() -> usize {
    let mut count = 0usize;
    unsafe {
        for idx in 0u32..32 {
            let mut dd = DISPLAY_DEVICEW {
                cb: size_of::<DISPLAY_DEVICEW>() as u32,
                ..Default::default()
            };
            if !EnumDisplayDevicesW(PCWSTR::null(), idx, &mut dd, 0).as_bool() {
                break;
            }
            if (dd.StateFlags.0 & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP.0) == 0 {
                continue;
            }
            let len = dd
                .DeviceString
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(dd.DeviceString.len());
            let name = String::from_utf16_lossy(&dd.DeviceString[..len]);
            if name.trim().eq_ignore_ascii_case(AMYUNI_DEVICE_STRING) {
                count += 1;
            }
        }
    }
    count
}

/// Install the bundled WHQL-signed Amyuni virtual display driver (requires Administrator / UAC).
pub fn install_vdd_driver() -> Result<()> {
    if is_vdd_driver_installed() {
        info!("Windows virtual display driver already installed");
        return Ok(());
    }
    let inf_path = vdd_inf_path().context(
        "未找到 usbmmidd_v2\\usbmmIdd.inf，请使用完整 Windows 发行包解压运行",
    )?;
    let inf_str = inf_path.to_string_lossy().to_string();
    let inf_wide = to_wide_z(&inf_str);
    // SPDRP_HARDWAREID requires a double-NUL-terminated REG_MULTI_SZ string.
    let mut hw_id_multi = to_wide_z(AMYUNI_HARDWARE_ID);
    hw_id_multi.push(0);
    let hw_id_z = to_wide_z(AMYUNI_HARDWARE_ID);

    unsafe {
        let mut class_guid = GUID::zeroed();
        let mut class_name = [0u16; 64];
        SetupDiGetINFClassW(
            PCWSTR::from_raw(inf_wide.as_ptr()),
            &mut class_guid,
            &mut class_name,
            None,
        )
        .context("SetupDiGetINFClassW failed")?;

        let raw_set = SetupDiCreateDeviceInfoList(Some(&class_guid), None)
            .context("SetupDiCreateDeviceInfoList failed")?;
        let dev_set = DevInfoSet(raw_set);

        let mut dev_data = SP_DEVINFO_DATA {
            cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
            ClassGuid: class_guid,
            ..Default::default()
        };
        SetupDiCreateDeviceInfoW(
            dev_set.0,
            PCWSTR::from_raw(class_name.as_ptr()),
            &class_guid,
            PCWSTR::null(),
            None,
            DICD_GENERATE_ID,
            Some(&mut dev_data),
        )
        .context("SetupDiCreateDeviceInfoW failed")?;

        let prop_bytes = std::slice::from_raw_parts(
            hw_id_multi.as_ptr() as *const u8,
            hw_id_multi.len() * size_of::<u16>(),
        );
        SetupDiSetDeviceRegistryPropertyW(
            dev_set.0,
            &mut dev_data,
            SPDRP_HARDWAREID,
            Some(prop_bytes),
        )
        .context("SetupDiSetDeviceRegistryPropertyW(SPDRP_HARDWAREID) failed")?;

        SetupDiCallClassInstaller(DIF_REGISTERDEVICE, dev_set.0, Some(&dev_data))
            .context("SetupDiCallClassInstaller(DIF_REGISTERDEVICE) failed")?;

        let mut reboot_required = BOOL(0);
        if let Err(e) = UpdateDriverForPlugAndPlayDevicesW(
            None,
            PCWSTR::from_raw(hw_id_z.as_ptr()),
            PCWSTR::from_raw(inf_wide.as_ptr()),
            INSTALLFLAG_FORCE,
            Some(&mut reboot_required),
        ) {
            // Roll back the newly registered root-enumerated device node so failed installs
            // do not leave an orphan broken device behind in Device Manager.
            let remove_params = SP_REMOVEDEVICE_PARAMS {
                ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                    cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                    InstallFunction: DIF_REMOVE,
                },
                Scope: DI_REMOVEDEVICE_GLOBAL,
                HwProfile: 0,
            };
            let _ = SetupDiSetClassInstallParamsW(
                dev_set.0,
                Some(&dev_data),
                Some(&remove_params.ClassInstallHeader),
                size_of::<SP_REMOVEDEVICE_PARAMS>() as u32,
            );
            let _ = SetupDiCallClassInstaller(DIF_REMOVE, dev_set.0, Some(&dev_data));
            return Err(e).context(
                "UpdateDriverForPlugAndPlayDevicesW failed (Administrator privileges required)",
            );
        }
    }

    info!("Amyuni Windows virtual display driver installed");
    Ok(())
}

/// Uninstall the Amyuni virtual display driver (requires Administrator / UAC).
pub fn uninstall_vdd_driver() -> Result<()> {
    // Best-effort unplug any active virtual monitors first.
    let active = active_virtual_monitor_count();
    for _ in 0..active {
        let _ = plug_out_virtual_monitor();
    }

    unsafe {
        let raw_set = SetupDiGetClassDevsW(
            None,
            PCWSTR::null(),
            None,
            DIGCF_ALLCLASSES | DIGCF_PRESENT,
        )
        .context("SetupDiGetClassDevsW failed")?;
        let dev_set = DevInfoSet(raw_set);

        let mut idx = 0u32;
        loop {
            let mut dev_data = SP_DEVINFO_DATA {
                cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInfo(dev_set.0, idx, &mut dev_data).is_err() {
                if GetLastError() == ERROR_NO_MORE_ITEMS {
                    break;
                }
                break;
            }
            idx += 1;

            let mut buf = [0u8; 512];
            if SetupDiGetDeviceRegistryPropertyW(
                dev_set.0,
                &dev_data,
                SPDRP_HARDWAREID,
                None,
                Some(&mut buf),
                None,
            )
            .is_err()
            {
                continue;
            }
            let wide: Vec<u16> = buf
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            let hw = String::from_utf16_lossy(&wide);
            if !hw
                .split('\0')
                .any(|s| s.eq_ignore_ascii_case(AMYUNI_HARDWARE_ID))
            {
                continue;
            }

            let remove_params = SP_REMOVEDEVICE_PARAMS {
                ClassInstallHeader: SP_CLASSINSTALL_HEADER {
                    cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
                    InstallFunction: DIF_REMOVE,
                },
                Scope: DI_REMOVEDEVICE_GLOBAL,
                HwProfile: 0,
            };
            let _ = SetupDiSetClassInstallParamsW(
                dev_set.0,
                Some(&dev_data),
                Some(&remove_params.ClassInstallHeader),
                size_of::<SP_REMOVEDEVICE_PARAMS>() as u32,
            );
            SetupDiCallClassInstaller(DIF_REMOVE, dev_set.0, Some(&dev_data))
                .context("SetupDiCallClassInstaller(DIF_REMOVE) failed")?;
        }
    }

    info!("Amyuni Windows virtual display driver uninstalled");
    Ok(())
}

/// Plug in one virtual display monitor via the installed Amyuni IDD driver.
pub fn plug_in_virtual_monitor() -> Result<()> {
    let before = active_virtual_monitor_count();
    if before >= MAX_VIRTUAL_MONITORS {
        bail!("已达到虚拟显示器上限 ({MAX_VIRTUAL_MONITORS})");
    }
    send_vdd_ioctl(true)?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if active_virtual_monitor_count() > before {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    info!(
        before,
        after = active_virtual_monitor_count(),
        "plugged in Windows virtual monitor"
    );
    Ok(())
}

/// Plug out one virtual display monitor via the installed Amyuni IDD driver.
pub fn plug_out_virtual_monitor() -> Result<()> {
    let before = active_virtual_monitor_count();
    if before == 0 {
        return Ok(());
    }
    send_vdd_ioctl(false)?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if active_virtual_monitor_count() < before {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    info!(
        before,
        after = active_virtual_monitor_count(),
        "plugged out Windows virtual monitor"
    );
    Ok(())
}

/// Launch `relaydesk-app.exe <flag>` elevated via UAC (`--install-vdd` / `--uninstall-vdd`).
pub fn launch_elevated_vdd_action(flag: &str) -> Result<()> {
    let exe = std::env::current_exe().context("failed to resolve current exe")?;
    let exe_wide = to_wide_z(&exe.to_string_lossy());
    let arg_wide = to_wide_z(flag);
    let hinst = unsafe {
        ShellExecuteW(
            None,
            w!("runas"),
            PCWSTR::from_raw(exe_wide.as_ptr()),
            PCWSTR::from_raw(arg_wide.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (hinst.0 as isize) <= 32 {
        warn!(flag, code = hinst.0 as isize, "ShellExecuteW(runas) declined or failed");
        bail!("无法以管理员权限启动虚拟显示器操作（可能取消了 UAC 授权）");
    }
    Ok(())
}

fn send_vdd_ioctl(plug_in: bool) -> Result<()> {
    let cmd: [u8; 4] = [if plug_in { 0x10 } else { 0x00 }, 0x00, 0x00, 0x00];
    unsafe {
        let path = open_vdd_device_path()?;
        let handle: HANDLE = CreateFileW(
            PCWSTR::from_raw(path.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
        .context("CreateFileW on Amyuni VDD device failed")?;

        let mut returned = 0u32;
        let res = DeviceIoControl(
            handle,
            AMYUNI_IOCTL_PLUG_MONITOR,
            Some(cmd.as_ptr().cast()),
            cmd.len() as u32,
            None,
            0,
            Some(&mut returned),
            None,
        );
        let _ = CloseHandle(handle);
        res.context("DeviceIoControl on Amyuni VDD failed")?;
    }
    Ok(())
}

unsafe fn open_vdd_device_path() -> Result<Vec<u16>> {
    let raw_set = unsafe {
        SetupDiGetClassDevsW(
            Some(&AMYUNI_INTERFACE_GUID),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
        .context("Amyuni VDD device interface not present")?
    };
    let dev_set = DevInfoSet(raw_set);

    let mut iface = SP_DEVICE_INTERFACE_DATA {
        cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
        ..Default::default()
    };
    unsafe {
        SetupDiEnumDeviceInterfaces(dev_set.0, None, &AMYUNI_INTERFACE_GUID, 0, &mut iface)
            .context("SetupDiEnumDeviceInterfaces failed (VDD driver not installed)")?;
    }

    let mut required = 0u32;
    let first = unsafe {
        SetupDiGetDeviceInterfaceDetailW(
            dev_set.0,
            &iface,
            None,
            0,
            Some(&mut required),
            None,
        )
    };
    if first.is_err() && unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER {
        first.context("SetupDiGetDeviceInterfaceDetailW size query failed")?;
    }
    if required < size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32 {
        bail!("invalid SetupDi device interface detail size {required}");
    }

    // Allocate u32-backed storage so casting to `*mut SP_DEVICE_INTERFACE_DETAIL_DATA_W`
    // satisfies 4-byte alignment (avoiding UB from casting a 1-byte-aligned `Vec<u8>`).
    let mut storage = vec![0u32; (required as usize).div_ceil(size_of::<u32>())];
    let storage_bytes = storage.len() * size_of::<u32>();
    let detail_ptr = storage.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
    unsafe {
        (*detail_ptr).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
        SetupDiGetDeviceInterfaceDetailW(
            dev_set.0,
            &iface,
            Some(detail_ptr),
            required,
            Some(&mut required),
            None,
        )
        .context("SetupDiGetDeviceInterfaceDetailW failed")?;

        let path_ptr = std::ptr::addr_of!((*detail_ptr).DevicePath) as *const u16;
        let offset = (path_ptr as usize) - (storage.as_ptr() as usize);
        let max_u16 = (storage_bytes.saturating_sub(offset)) / size_of::<u16>();
        let mut out = Vec::with_capacity(max_u16);
        for i in 0..max_u16 {
            let c = *path_ptr.add(i);
            out.push(c);
            if c == 0 {
                break;
            }
        }
        if out.last().copied() != Some(0) {
            out.push(0);
        }
        Ok(out)
    }
}
