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
    use tracing::warn;
    use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BLACK_BRUSH, BeginPaint, EndPaint, FillRect, GetStockObject, HBRUSH, PAINTSTRUCT,
        UpdateWindow,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_EXSTYLE,
        GetMessageW, GetSystemMetrics, GetWindowDisplayAffinity, GetWindowLongPtrW, HWND_TOPMOST,
        KillTimer, LWA_ALPHA, MSG, PM_REMOVE, PeekMessageW, PostMessageW, PostQuitMessage,
        RegisterClassW, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
        SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetLayeredWindowAttributes, SetTimer,
        SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage,
        WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE,
        WM_ERASEBKGND, WM_PAINT, WM_QUIT, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };
    use windows::core::{PCWSTR, w};

    const TIMER_KEEP_TOP_ID: usize = 1;

    thread_local! {
        /// Tracks the single committed blackout HWND on the blackout UI thread so destroying
        /// rejected fallback windows in `create_protected_blackout_window` never posts `WM_QUIT`.
        static COMMITTED_BLACKOUT_HWND: Cell<isize> = const { Cell::new(0) };
    }

    pub struct WinBlackout {
        hwnd_raw: usize,
        alive: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl WinBlackout {
        pub fn start() -> Result<(Self, &'static str)> {
            let (tx, rx) = mpsc::channel::<Result<(usize, &'static str)>>();
            let alive = Arc::new(AtomicBool::new(false));
            let alive_thread = Arc::clone(&alive);
            let thread = std::thread::Builder::new()
                .name("relaydesk-privacy-blackout".into())
                .spawn(move || run_blackout_window(tx, alive_thread))
                .context("spawn privacy blackout thread failed")?;

            match rx.recv() {
                Ok(Ok((hwnd_raw, strategy))) => Ok((
                    Self {
                        hwnd_raw,
                        alive,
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
            if self.hwnd_raw != 0 && self.alive.load(Ordering::Acquire) {
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(self.hwnd_raw as *mut _)),
                        WM_CLOSE,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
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
        tx: mpsc::Sender<Result<(usize, &'static str)>>,
        alive: Arc<AtomicBool>,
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

            alive.store(true, Ordering::Release);
            let _ = tx.send(Ok((hwnd.0 as usize, strategy)));

            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            alive.store(false, Ordering::Release);
            COMMITTED_BLACKOUT_HWND.set(0);
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_blackout {
    use anyhow::{Context, Result, bail};
    use x11rb::connection::{Connection, RequestConnection};
    use x11rb::protocol::randr;
    use x11rb::rust_connection::RustConnection;

    type SavedRamp = (randr::Crtc, Vec<u16>, Vec<u16>, Vec<u16>);

    pub struct X11GammaBlackout {
        conn: RustConnection,
        saved: Vec<SavedRamp>,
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

            let mut saved = Vec::new();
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
                    let zeros = vec![0u16; size];
                    randr::set_crtc_gamma(&conn, crtc, &zeros, &zeros, &zeros)?.check()?;
                    saved.push((crtc, cur.red, cur.green, cur.blue));
                }
            }
            if saved.is_empty() {
                bail!("no active XRandR CRTC with programmable gamma");
            }
            let _ = conn.flush();
            Ok(Self { conn, saved })
        }
    }

    impl Drop for X11GammaBlackout {
        fn drop(&mut self) {
            for (crtc, r, g, b) in &self.saved {
                let _ = randr::set_crtc_gamma(&self.conn, *crtc, r, g, b);
            }
            let _ = self.conn.flush();
        }
    }
}
