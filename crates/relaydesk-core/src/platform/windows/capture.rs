use super::*;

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

pub const NO_ATTACHED_OUTPUTS_ERR: &str = "no attached display output found";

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

    pub(super) fn new_with_shared(shared_monitor: ActiveMonitorShared) -> Result<Self> {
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
