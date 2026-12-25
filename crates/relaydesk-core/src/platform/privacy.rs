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
}

impl PrivacyBlackoutGuard {
    pub fn activate() -> Self {
        #[cfg(target_os = "windows")]
        {
            match win_blackout::WinBlackout::start() {
                Ok(inner) => {
                    info!("host privacy blackout activated (Windows WDA_EXCLUDEFROMCAPTURE)");
                    Self {
                        _inner: Some(inner),
                    }
                }
                Err(e) => {
                    warn!(error = %e, "failed to activate Windows privacy blackout");
                    Self { _inner: None }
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
                    }
                }
                Err(e) => {
                    debug!(error = %e, "Linux privacy blackout unavailable on current session");
                    Self { _inner: None }
                }
            }
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        {
            debug!("privacy blackout is not supported on this platform");
            Self { _unsupported: () }
        }
    }
}

#[cfg(target_os = "windows")]
mod win_blackout {
    use anyhow::{Context, Result, bail};
    use std::sync::mpsc;
    use std::thread::JoinHandle;
    use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetSystemMetrics, HWND_TOPMOST, KillTimer, LWA_ALPHA, MSG, PostMessageW, PostQuitMessage,
        RegisterClassW, SM_CXSCREEN, SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN,
        SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, SetWindowPos,
        ShowWindow, TranslateMessage, WDA_EXCLUDEFROMCAPTURE, WM_CLOSE, WM_DESTROY,
        WM_DISPLAYCHANGE, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };
    use windows::core::{PCWSTR, w};

    const TIMER_KEEP_TOP_ID: usize = 1;

    pub struct WinBlackout {
        hwnd_raw: usize,
        thread: Option<JoinHandle<()>>,
    }

    impl WinBlackout {
        pub fn start() -> Result<Self> {
            let (tx, rx) = mpsc::channel::<Result<usize>>();
            let thread = std::thread::Builder::new()
                .name("relaydesk-privacy-blackout".into())
                .spawn(move || run_blackout_window(tx))
                .context("spawn privacy blackout thread failed")?;

            match rx.recv() {
                Ok(Ok(hwnd_raw)) => Ok(Self {
                    hwnd_raw,
                    thread: Some(thread),
                }),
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
            if self.hwnd_raw != 0 {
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
                unsafe {
                    PostQuitMessage(0);
                }
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    fn run_blackout_window(tx: mpsc::Sender<Result<usize>>) {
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
            let ex_style = WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_TRANSPARENT
                | WS_EX_NOACTIVATE
                | WS_EX_LAYERED;

            let hwnd = match CreateWindowExW(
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
            ) {
                Ok(h) => h,
                Err(e) => {
                    let _ = tx.send(Err(anyhow::anyhow!("CreateWindowExW failed: {e}")));
                    return;
                }
            };

            // CRITICAL: Enable `WDA_EXCLUDEFROMCAPTURE` BEFORE showing the window so
            // pre-Win10-2004 hosts abort safely instead of blacking out the remote viewer.
            if let Err(e) = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) {
                let _ = DestroyWindow(hwnd);
                let _ = tx.send(Err(anyhow::anyhow!(
                    "SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) unsupported (requires Windows 10 2004+): {e}"
                )));
                return;
            }

            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
            let _ = SetTimer(Some(hwnd), TIMER_KEEP_TOP_ID, 500, None);

            let _ = tx.send(Ok(hwnd.0 as usize));

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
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
