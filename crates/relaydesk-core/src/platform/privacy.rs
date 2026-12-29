#[cfg(not(target_os = "windows"))]
use tracing::debug;
#[cfg(any(target_os = "windows", target_os = "linux"))]
use tracing::info;
#[cfg(target_os = "windows")]
use tracing::warn;

/// RAII guard that blacks out the host's local physical monitor(s) while a remote viewer
/// is connected, without locking the OS session and while keeping remote screen capture visible.
/// Dropping the guard immediately restores the local display.
pub struct PrivacyBlackoutGuard {
    #[cfg(target_os = "windows")]
    _inner: Option<win_blackout::WinBlackout>,
    #[cfg(target_os = "linux")]
    _inner: Option<linux_blackout::X11GammaBlackout>,
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    _unsupported: (),
    failure_reason: Option<String>,
}

impl PrivacyBlackoutGuard {
    pub fn activate() -> Self {
        #[cfg(target_os = "windows")]
        {
            match win_blackout::WinBlackout::start() {
                Ok((inner, strategy)) => {
                    info!(
                        strategy,
                        "host privacy blackout activated (Windows WDA_EXCLUDEFROMCAPTURE)"
                    );
                    Self {
                        _inner: Some(inner),
                        failure_reason: None,
                    }
                }
                Err(e) => {
                    warn!(error = %e, "failed to activate Windows privacy blackout");
                    Self {
                        _inner: None,
                        failure_reason: Some(e.to_string()),
                    }
                }
            }
        }
        #[cfg(target_os = "linux")]
        {
            match linux_blackout::X11GammaBlackout::start() {
                Ok(inner) => {
                    info!("host privacy blackout activated (Linux X11 RandR gamma)");
                    Self {
                        _inner: Some(inner),
                        failure_reason: None,
                    }
                }
                Err(e) => {
                    debug!(error = %e, "Linux privacy blackout unavailable on current session");
                    Self {
                        _inner: None,
                        failure_reason: Some(e.to_string()),
                    }
                }
            }
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        {
            debug!("privacy blackout is not supported on this platform");
            Self {
                _unsupported: (),
                failure_reason: Some("privacy blackout is not supported on this OS".to_string()),
            }
        }
    }

    /// Human-readable error message when privacy blackout failed to activate on the host.
    pub fn failure_reason(&self) -> Option<&str> {
        self.failure_reason.as_deref()
    }
}

#[cfg(target_os = "windows")]
mod win_blackout {
    use anyhow::{Context, Result, bail};
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, mpsc};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};
    use tracing::warn;
    use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BLACK_BRUSH, BeginPaint, EndPaint, FillRect, GetStockObject, HBRUSH, PAINTSTRUCT,
        UpdateWindow,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_EXSTYLE,
        GetMessageW, GetSystemMetrics, GetWindowDisplayAffinity, GetWindowLongPtrW, HWND_TOPMOST,
        KillTimer, LWA_ALPHA, MSG, PM_REMOVE, PeekMessageW, PostMessageW, PostQuitMessage,
        PostThreadMessageW, RegisterClassW, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN,
        SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOWNOACTIVATE,
        SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
        SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, SetWindowLongPtrW,
        SetWindowPos, ShowWindow, TranslateMessage, WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE,
        WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE, WM_ERASEBKGND, WM_PAINT, WM_QUIT, WM_TIMER,
        WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT, WS_POPUP,
    };
    use windows::core::{PCWSTR, w};

    const TIMER_KEEP_TOP_ID: usize = 1;
    const DROP_JOIN_TIMEOUT: Duration = Duration::from_millis(1500);
    const DROP_QUIT_FALLBACK_AFTER: Duration = Duration::from_millis(500);

    thread_local! {
        /// Tracks the single committed blackout HWND on the blackout UI thread so destroying
        /// rejected fallback windows in `create_protected_blackout_window` never posts `WM_QUIT`.
        static COMMITTED_BLACKOUT_HWND: Cell<isize> = const { Cell::new(0) };
    }

    pub struct WinBlackout {
        hwnd_raw: usize,
        thread_id: u32,
        alive: Arc<AtomicBool>,
        stop_requested: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl WinBlackout {
        pub fn start() -> Result<(Self, &'static str)> {
            let (tx, rx) = mpsc::channel::<Result<(usize, u32, &'static str)>>();
            let alive = Arc::new(AtomicBool::new(false));
            let stop_requested = Arc::new(AtomicBool::new(false));
            let alive_thread = Arc::clone(&alive);
            let stop_thread = Arc::clone(&stop_requested);
            let thread = std::thread::Builder::new()
                .name("relaydesk-privacy-blackout".into())
                .spawn(move || run_blackout_window(tx, alive_thread, stop_thread))
                .context("spawn privacy blackout thread failed")?;

            match rx.recv() {
                Ok(Ok((hwnd_raw, thread_id, strategy))) => Ok((
                    Self {
                        hwnd_raw,
                        thread_id,
                        alive,
                        stop_requested,
                        thread: Some(thread),
                    },
                    strategy,
                )),
                Ok(Err(e)) => {
                    let _ = thread.join();
                    Err(e)
                }
                Err(_) => {
                    let _ = thread.join();
                    bail!("privacy blackout thread terminated unexpectedly");
                }
            }
        }
    }

    impl Drop for WinBlackout {
        fn drop(&mut self) {
            self.stop_requested.store(true, Ordering::Release);
            let mut sent_quit_fallback = false;

            if self.hwnd_raw != 0 && self.alive.load(Ordering::Acquire) {
                unsafe {
                    if let Err(e) = PostMessageW(
                        Some(HWND(self.hwnd_raw as *mut _)),
                        WM_CLOSE,
                        WPARAM(0),
                        LPARAM(0),
                    ) {
                        warn!(
                            error = %e,
                            "PostMessageW(WM_CLOSE) failed during WinBlackout drop; falling back to PostThreadMessageW(WM_QUIT)"
                        );
                        if self.thread_id != 0 {
                            let _ = PostThreadMessageW(
                                self.thread_id,
                                WM_QUIT,
                                WPARAM(0),
                                LPARAM(0),
                            );
                            sent_quit_fallback = true;
                        }
                    }
                }
            }

            if let Some(handle) = self.thread.take() {
                if handle.thread().id() == std::thread::current().id() {
                    return;
                }
                let start = Instant::now();
                while !handle.is_finished() && start.elapsed() < DROP_JOIN_TIMEOUT {
                    if !sent_quit_fallback
                        && self.thread_id != 0
                        && start.elapsed() >= DROP_QUIT_FALLBACK_AFTER
                    {
                        sent_quit_fallback = true;
                        unsafe {
                            let _ = PostThreadMessageW(
                                self.thread_id,
                                WM_QUIT,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                if handle.is_finished() {
                    let _ = handle.join();
                } else {
                    warn!(
                        "WinBlackout UI thread did not exit within {:?}; detaching to prevent Drop deadlock",
                        DROP_JOIN_TIMEOUT
                    );
                }
            }
        }
    }

    fn virtual_screen_bounds() -> (i32, i32, i32, i32) {
        unsafe {
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            if vw > 0 && vh > 0 {
                (
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                    vw,
                    vh,
                )
            } else {
                (
                    0,
                    0,
                    GetSystemMetrics(SM_CXSCREEN).max(1024),
                    GetSystemMetrics(SM_CYSCREEN).max(768),
                )
            }
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => unsafe {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                if !hdc.is_invalid() {
                    let black_brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
                    let _ = FillRect(hdc, &ps.rcPaint, black_brush);
                    let _ = EndPaint(hwnd, &ps);
                }
                LRESULT(0)
            },
            WM_TIMER if wparam.0 == TIMER_KEEP_TOP_ID => {
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                    );
                }
                LRESULT(0)
            }
            WM_DISPLAYCHANGE => {
                let (x, y, w, h) = virtual_screen_bounds();
                unsafe {
                    let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_KEEP_TOP_ID);
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                if hwnd.0 as isize == COMMITTED_BLACKOUT_HWND.get() {
                    COMMITTED_BLACKOUT_HWND.set(0);
                    unsafe {
                        PostQuitMessage(0);
                    }
                }
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    unsafe fn verify_exclude_from_capture(hwnd: HWND) -> Result<()> {
        let mut affinity = 0u32;
        unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) }
            .context("GetWindowDisplayAffinity failed")?;
        if affinity != WDA_EXCLUDEFROMCAPTURE.0 {
            bail!(
                "window display affinity mismatch: expected {}, got {}",
                WDA_EXCLUDEFROMCAPTURE.0,
                affinity
            );
        }
        Ok(())
    }

    unsafe fn create_protected_blackout_window(
        hinst: HINSTANCE,
        class_name: PCWSTR,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) -> Result<(HWND, &'static str)> {
        let full_ex = WS_EX_TOPMOST
            | WS_EX_TOOLWINDOW
            | WS_EX_TRANSPARENT
            | WS_EX_NOACTIVATE
            | WS_EX_LAYERED;
        let non_layered_ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        let strategies: [(&str, WINDOW_EX_STYLE, bool); 3] = [
            // Initialize layered surface BEFORE calling SetWindowDisplayAffinity (fixes Win10 21H2
            // returning ERROR_NOT_ENOUGH_MEMORY / 0x80070008 on uninitialized layered windows).
            ("layered-init-first", full_ex, true),
            // Apply WDA_EXCLUDEFROMCAPTURE before adding WS_EX_LAYERED | WS_EX_TRANSPARENT, then
            // re-verify affinity so click-through never disables capture exclusion silently.
            ("non-layered-then-layer", non_layered_ex, false),
            // Minimal topmost popup first, then add tool/noactivate/click-through styles.
            ("minimal-popup-then-style", WS_EX_TOPMOST, false),
        ];

        let mut errors = Vec::new();
        for (name, ex_style, layered_first) in strategies {
            let hwnd = match unsafe {
                CreateWindowExW(
                    ex_style,
                    class_name,
                    w!("RelayDesk Privacy Screen"),
                    WS_POPUP,
                    x,
                    y,
                    w,
                    h,
                    None,
                    None,
                    Some(hinst),
                    None,
                )
            } {
                Ok(h) => h,
                Err(e) => {
                    warn!(strategy = name, error = %e, "privacy blackout CreateWindowExW failed");
                    errors.push(format!("{name}: CreateWindowExW: {e}"));
                    continue;
                }
            };

            let step_res: Result<()> = (|| unsafe {
                if layered_first {
                    SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA)
                        .context("SetLayeredWindowAttributes failed")?;
                    SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)
                        .context("SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed")?;
                    verify_exclude_from_capture(hwnd)?;
                } else {
                    // CRITICAL: Keep window hidden until WDA_EXCLUDEFROMCAPTURE succeeds so
                    // unsupported hosts abort safely instead of blacking out the remote viewer.
                    SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)
                        .context("SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed")?;
                    let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                    let target = cur | full_ex.0 as isize;
                    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, target);
                    SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA)
                        .context("SetLayeredWindowAttributes(after affinity) failed")?;
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                    );
                    verify_exclude_from_capture(hwnd)?;
                }
                Ok(())
            })();

            match step_res {
                Ok(()) => return Ok((hwnd, name)),
                Err(e) => {
                    warn!(strategy = name, error = %e, "privacy blackout strategy failed");
                    errors.push(format!("{name}: {e:#}"));
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                }
            }
        }

        bail!(
            "all Windows privacy blackout strategies failed ({})",
            errors.join("; ")
        )
    }

    fn run_blackout_window(
        tx: mpsc::Sender<Result<(usize, u32, &'static str)>>,
        alive: Arc<AtomicBool>,
        stop_requested: Arc<AtomicBool>,
    ) {
        COMMITTED_BLACKOUT_HWND.set(0);
        unsafe {
            let hmod = match GetModuleHandleW(PCWSTR::null()) {
                Ok(m) => m,
                Err(e) => {
                    let _ = tx.send(Err(anyhow::anyhow!("GetModuleHandleW failed: {e}")));
                    return;
                }
            };
            let hinst = HINSTANCE(hmod.0);
            let class_name = w!("RelayDeskPrivacyBlackoutClass");
            let black_brush = HBRUSH(GetStockObject(BLACK_BRUSH).0);
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinst,
                lpszClassName: class_name,
                hbrBackground: black_brush,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let (x, y, w, h) = virtual_screen_bounds();
            let (hwnd, strategy) = match create_protected_blackout_window(hinst, class_name, x, y, w, h) {
                Ok(pair) => pair,
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            };

            COMMITTED_BLACKOUT_HWND.set(hwnd.0 as isize);
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, WM_QUIT, WM_QUIT, PM_REMOVE).as_bool() {}

            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
            let _ = UpdateWindow(hwnd);
            let _ = SetTimer(Some(hwnd), TIMER_KEEP_TOP_ID, 500, None);

            let thread_id = GetCurrentThreadId();
            alive.store(true, Ordering::Release);
            let _ = tx.send(Ok((hwnd.0 as usize, thread_id, strategy)));

            let mut closing = false;
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                if !closing && stop_requested.load(Ordering::Acquire) {
                    closing = true;
                    let _ = KillTimer(Some(hwnd), TIMER_KEEP_TOP_ID);
                    let _ = DestroyWindow(hwnd);
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            // Ensure the overlay window is destroyed even if `PostThreadMessageW(WM_QUIT)`
            // exited `GetMessageW` directly without passing through `WM_CLOSE`.
            if COMMITTED_BLACKOUT_HWND.get() != 0 {
                let _ = KillTimer(Some(hwnd), TIMER_KEEP_TOP_ID);
                let _ = DestroyWindow(hwnd);
                COMMITTED_BLACKOUT_HWND.set(0);
            }
            alive.store(false, Ordering::Release);
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_blackout {
    use anyhow::{Context, Result, bail};
    use serde::{Deserialize, Serialize};
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, Once};
    use x11rb::connection::{Connection, RequestConnection};
    use x11rb::protocol::randr;
    use x11rb::rust_connection::RustConnection;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    struct SavedRamp {
        crtc: randr::Crtc,
        red: Vec<u16>,
        green: Vec<u16>,
        blue: Vec<u16>,
    }

    static ACTIVE_X11_RAMPS: Mutex<Vec<SavedRamp>> = Mutex::new(Vec::new());
    static ATEXIT_REGISTERED: Once = Once::new();

    unsafe extern "C" {
        fn atexit(func: extern "C" fn()) -> std::ffi::c_int;
    }

    extern "C" fn restore_active_x11_gamma_atexit() {
        let ramps = match ACTIVE_X11_RAMPS.try_lock() {
            Ok(mut guard) if !guard.is_empty() => std::mem::take(&mut *guard),
            _ => return,
        };
        if let Ok((conn, _)) = RustConnection::connect(None) {
            let _ = restore_ramps_on_conn(&conn, &ramps);
        }
        let _ = fs::remove_file(gamma_backup_path());
    }

    fn ensure_atexit_registered() {
        ATEXIT_REGISTERED.call_once(|| unsafe {
            let _ = atexit(restore_active_x11_gamma_atexit);
        });
    }

    fn is_all_zero(r: &[u16], g: &[u16], b: &[u16]) -> bool {
        r.iter().all(|&v| v == 0) && g.iter().all(|&v| v == 0) && b.iter().all(|&v| v == 0)
    }

    fn linear_gamma_ramp(size: usize) -> Vec<u16> {
        if size <= 1 {
            return vec![u16::MAX; size];
        }
        let denom = (size - 1) as u64;
        (0..size)
            .map(|i| (((i as u64) * (u16::MAX as u64) + denom / 2) / denom) as u16)
            .collect()
    }

    fn gamma_backup_path() -> PathBuf {
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            PathBuf::from(dir).join("relaydesk-x11-gamma-backup.json")
        } else {
            std::env::temp_dir().join("relaydesk-x11-gamma-backup.json")
        }
    }

    fn load_backup_file(path: &Path) -> Vec<SavedRamp> {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<Vec<SavedRamp>>(&s).ok())
            .unwrap_or_default()
    }

    fn write_backup_file(path: &Path, ramps: &[SavedRamp]) {
        if let Ok(json) = serde_json::to_vec(ramps)
            && let Ok(mut file) = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(path)
        {
            let _ = file.write_all(&json);
        }
    }

    /// Resolve a safe restore gamma ramp for `crtc`: if the current ramp is already all-zeros
    /// (e.g. left blacked out by a previous hard crash), recover from the persisted backup file
    /// when available or fall back to a neutral linear identity ramp so we never record `[0; N]`.
    fn resolve_restore_ramp(
        crtc: randr::Crtc,
        size: usize,
        red: Vec<u16>,
        green: Vec<u16>,
        blue: Vec<u16>,
        backup: &[SavedRamp],
    ) -> SavedRamp {
        if !is_all_zero(&red, &green, &blue) {
            return SavedRamp {
                crtc,
                red,
                green,
                blue,
            };
        }
        if let Some(prev) = backup.iter().find(|r| {
            r.crtc == crtc
                && r.red.len() == size
                && r.green.len() == size
                && r.blue.len() == size
                && !is_all_zero(&r.red, &r.green, &r.blue)
        }) {
            return prev.clone();
        }
        let linear = linear_gamma_ramp(size);
        SavedRamp {
            crtc,
            red: linear.clone(),
            green: linear.clone(),
            blue: linear,
        }
    }

    fn restore_ramps_on_conn(conn: &RustConnection, ramps: &[SavedRamp]) -> bool {
        let mut all_ok = true;
        for ramp in ramps {
            if randr::set_crtc_gamma(conn, ramp.crtc, &ramp.red, &ramp.green, &ramp.blue).is_err() {
                all_ok = false;
            }
        }
        if conn.flush().is_err() {
            all_ok = false;
        }
        all_ok
    }

    pub struct X11GammaBlackout {
        conn: RustConnection,
        saved: Vec<SavedRamp>,
        backup_path: PathBuf,
    }

    impl X11GammaBlackout {
        pub fn start() -> Result<Self> {
            let (conn, _) =
                RustConnection::connect(None).context("connect X11 for privacy blackout failed")?;
            if conn.extension_information("XWAYLAND")?.is_some() {
                bail!("XWayland does not support hardware CRTC gamma blackout");
            }
            let ver = randr::query_version(&conn, 1, 3)?.reply()?;
            if (ver.major_version, ver.minor_version) < (1, 3) {
                bail!("XRandR < 1.3");
            }

            let backup_path = gamma_backup_path();
            let prior_backup = load_backup_file(&backup_path);

            // Pass 1 (read-only): snapshot all active CRTC ramps before mutating any display.
            let mut planned: Vec<(SavedRamp, usize)> = Vec::new();
            for screen in &conn.setup().roots {
                let res = randr::get_screen_resources_current(&conn, screen.root)?.reply()?;
                for crtc in res.crtcs {
                    let ci = randr::get_crtc_info(&conn, crtc, res.config_timestamp)?.reply()?;
                    if ci.mode == 0 {
                        continue;
                    }
                    let size = randr::get_crtc_gamma_size(&conn, crtc)?.reply()?.size as usize;
                    if size == 0 {
                        continue;
                    }
                    let cur = randr::get_crtc_gamma(&conn, crtc)?.reply()?;
                    let ramp = resolve_restore_ramp(
                        crtc,
                        size,
                        cur.red,
                        cur.green,
                        cur.blue,
                        &prior_backup,
                    );
                    planned.push((ramp, size));
                }
            }
            if planned.is_empty() {
                bail!("no active XRandR CRTC with programmable gamma");
            }

            // Persist the pre-blackout ramps so a subsequent launch after a hard crash
            // (SIGKILL/SIGSEGV) recovers original colors instead of capturing all-zeros.
            let planned_ramps: Vec<SavedRamp> = planned.iter().map(|(r, _)| r.clone()).collect();
            write_backup_file(&backup_path, &planned_ramps);
            ensure_atexit_registered();

            // Pass 2 (guarded mutation): wrap `conn` in `Self` before zeroing any CRTC so any
            // partial failure automatically rolls back every already-zeroed CRTC via `Drop`.
            let mut guard = Self {
                conn,
                saved: Vec::with_capacity(planned.len()),
                backup_path,
            };
            for (ramp, size) in planned {
                let zeros = vec![0u16; size];
                randr::set_crtc_gamma(&guard.conn, ramp.crtc, &zeros, &zeros, &zeros)?.check()?;
                guard.saved.push(ramp.clone());
                if let Ok(mut active) = ACTIVE_X11_RAMPS.lock() {
                    active.push(ramp);
                }
            }
            let _ = guard.conn.flush();
            Ok(guard)
        }
    }

    impl Drop for X11GammaBlackout {
        fn drop(&mut self) {
            if !self.saved.is_empty() {
                let ok = restore_ramps_on_conn(&self.conn, &self.saved);
                if !ok
                    && let Ok((fresh_conn, _)) = RustConnection::connect(None)
                {
                    let _ = restore_ramps_on_conn(&fresh_conn, &self.saved);
                }
            }
            if let Ok(mut active) = ACTIVE_X11_RAMPS.lock() {
                active.clear();
            }
            let _ = fs::remove_file(&self.backup_path);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        #[test]
        fn linear_gamma_ramp_spans_full_u16_range_monotonically() {
            let ramp = linear_gamma_ramp(256);
            assert_eq!(ramp.len(), 256);
            assert_eq!(ramp[0], 0);
            assert_eq!(ramp[255], u16::MAX);
            assert!(ramp.windows(2).all(|w| w[0] < w[1]));
        }

        #[test]
        fn resolve_restore_ramp_recovers_from_zeroed_crash_state() {
            let healthy = SavedRamp {
                crtc: 42,
                red: vec![0, 32768, 65535],
                green: vec![0, 30000, 65535],
                blue: vec![0, 28000, 65535],
            };

            // Normal non-zero ramp is preserved verbatim.
            let kept = resolve_restore_ramp(
                42,
                3,
                healthy.red.clone(),
                healthy.green.clone(),
                healthy.blue.clone(),
                &[],
            );
            assert_eq!(kept, healthy);

            // All-zero CRTC recovers original ramp from persisted crash backup.
            let recovered = resolve_restore_ramp(
                42,
                3,
                vec![0; 3],
                vec![0; 3],
                vec![0; 3],
                std::slice::from_ref(&healthy),
            );
            assert_eq!(recovered, healthy);

            // All-zero CRTC with no backup falls back to neutral linear identity ramp.
            let linear = resolve_restore_ramp(99, 4, vec![0; 4], vec![0; 4], vec![0; 4], &[]);
            assert_eq!(linear.red, linear_gamma_ramp(4));
            assert!(!is_all_zero(&linear.red, &linear.green, &linear.blue));
        }

        #[test]
        fn backup_file_roundtrips_with_owner_only_permissions() {
            let path = std::env::temp_dir().join(format!(
                "relaydesk-x11-gamma-test-{}.json",
                std::process::id()
            ));
            let ramps = vec![SavedRamp {
                crtc: 7,
                red: vec![0, 65535],
                green: vec![0, 65535],
                blue: vec![0, 65535],
            }];
            write_backup_file(&path, &ramps);
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            assert_eq!(load_backup_file(&path), ramps);
            let _ = fs::remove_file(&path);
        }
    }
}
