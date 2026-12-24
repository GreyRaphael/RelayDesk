use relaydesk_core::config::UiLanguage;
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ShowWindow,
    Quit,
}

fn tray_menu_labels(lang: UiLanguage) -> (&'static str, &'static str) {
    match lang {
        UiLanguage::Zh => ("显示 RelayDesk", "退出 RelayDesk"),
        UiLanguage::En => ("Show RelayDesk", "Quit RelayDesk"),
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use ksni::blocking::TrayMethods;
    use ksni::{Icon, MenuItem, Tray, menu::StandardItem};
    use tracing::warn;

    struct RelayDeskTray {
        tx: mpsc::UnboundedSender<TrayAction>,
        lang: UiLanguage,
    }

    fn build_tray_icon() -> Icon {
        // Crisp 24x24 ARGB32 network-byte-order monitor badge icon (zero external asset files).
        let size = 24i32;
        let mut data = vec![0u8; (size * size * 4) as usize];
        for y in 0..size {
            for x in 0..size {
                let idx = ((y * size + x) * 4) as usize;
                let border = x < 2 || x >= size - 2 || y < 2 || y >= size - 2;
                let inner_frame = (3..=20).contains(&x) && (4..=16).contains(&y);
                let stand = (10..=13).contains(&x) && (17..=20).contains(&y);
                let base = (7..=16).contains(&x) && (20..=21).contains(&y);
                let pixel = if border {
                    [0, 0, 0, 0]
                } else if inner_frame {
                    // Accent teal screen inside dark bezel
                    if x == 3 || x == 20 || y == 4 || y == 16 {
                        [255, 226, 232, 240]
                    } else {
                        [255, 37, 99, 235]
                    }
                } else if stand || base {
                    [255, 226, 232, 240]
                } else {
                    [0, 0, 0, 0]
                };
                data[idx..idx + 4].copy_from_slice(&pixel);
            }
        }
        Icon {
            width: size,
            height: size,
            data,
        }
    }

    impl Tray for RelayDeskTray {
        fn id(&self) -> String {
            "relaydesk".to_string()
        }

        fn title(&self) -> String {
            "RelayDesk".to_string()
        }

        fn icon_pixmap(&self) -> Vec<Icon> {
            vec![build_tray_icon()]
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            let _ = self.tx.send(TrayAction::ShowWindow);
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            let (show_lbl, quit_lbl) = tray_menu_labels(self.lang);
            vec![
                StandardItem {
                    label: show_lbl.to_string(),
                    activate: Box::new(|tray: &mut Self| {
                        let _ = tray.tx.send(TrayAction::ShowWindow);
                    }),
                    ..Default::default()
                }
                .into(),
                MenuItem::Separator,
                StandardItem {
                    label: quit_lbl.to_string(),
                    activate: Box::new(|tray: &mut Self| {
                        let _ = tray.tx.send(TrayAction::Quit);
                    }),
                    ..Default::default()
                }
                .into(),
            ]
        }
    }

    pub struct SystemTray {
        handle: Option<ksni::blocking::Handle<RelayDeskTray>>,
    }

    impl SystemTray {
        pub fn spawn(lang: UiLanguage) -> (Option<Self>, mpsc::UnboundedReceiver<TrayAction>) {
            let (tx, rx) = mpsc::unbounded_channel();
            match (RelayDeskTray { tx, lang }).spawn() {
                Ok(handle) => (Some(Self { handle: Some(handle) }), rx),
                Err(e) => {
                    warn!(error = %e, "Linux StatusNotifierItem tray unavailable (continuing without tray)");
                    (None, rx)
                }
            }
        }
    }

    impl Drop for SystemTray {
        fn drop(&mut self) {
            if let Some(h) = self.handle.take() {
                let _ = h.shutdown();
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use std::mem::size_of;
    use std::sync::{Mutex, OnceLock};
    use tracing::warn;
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, GetCursorPos, GetMessageW, IDI_APPLICATION, LoadIconW, MF_STRING, MSG,
        PostMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow, TPM_BOTTOMALIGN,
        TPM_NONOTIFY, TPM_RETURNCMD, TrackPopupMenu, TranslateMessage, WINDOW_EX_STYLE,
        WINDOW_STYLE, WM_CLOSE, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP, WM_USER,
        WNDCLASSW,
    };
    use windows::core::{PCWSTR, w};

    const WM_TRAY_ICON: u32 = WM_USER + 1;
    const CMD_SHOW: usize = 1;
    const CMD_QUIT: usize = 2;

    static TRAY_TX: OnceLock<Mutex<Option<mpsc::UnboundedSender<TrayAction>>>> = OnceLock::new();
    static TRAY_LANG: OnceLock<Mutex<UiLanguage>> = OnceLock::new();

    fn tray_tx() -> &'static Mutex<Option<mpsc::UnboundedSender<TrayAction>>> {
        TRAY_TX.get_or_init(|| Mutex::new(None))
    }

    fn tray_lang() -> UiLanguage {
        TRAY_LANG
            .get_or_init(|| Mutex::new(UiLanguage::Zh))
            .lock()
            .map(|g| *g)
            .unwrap_or(UiLanguage::Zh)
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn emit(action: TrayAction) {
        if let Ok(g) = tray_tx().lock() {
            if let Some(tx) = g.as_ref() {
                let _ = tx.send(action);
            }
        }
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TRAY_ICON => {
                let ev = (lparam.0 & 0xFFFF) as u32;
                if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
                    emit(TrayAction::ShowWindow);
                } else if ev == WM_RBUTTONUP {
                    unsafe {
                        if let Ok(menu) = CreatePopupMenu() {
                            let (show_lbl, quit_lbl) = tray_menu_labels(tray_lang());
                            let show_w = to_wide_null(show_lbl);
                            let quit_w = to_wide_null(quit_lbl);
                            let _ = AppendMenuW(
                                menu,
                                MF_STRING,
                                CMD_SHOW,
                                PCWSTR(show_w.as_ptr()),
                            );
                            let _ = AppendMenuW(
                                menu,
                                MF_STRING,
                                CMD_QUIT,
                                PCWSTR(quit_w.as_ptr()),
                            );
                            let mut pt = POINT::default();
                            let _ = GetCursorPos(&mut pt);
                            let _ = SetForegroundWindow(hwnd);
                            let chosen = TrackPopupMenu(
                                menu,
                                TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN,
                                pt.x,
                                pt.y,
                                None,
                                hwnd,
                                None,
                            );
                            let _ = DestroyMenu(menu);
                            match chosen.0 as usize {
                                CMD_SHOW => emit(TrayAction::ShowWindow),
                                CMD_QUIT => emit(TrayAction::Quit),
                                _ => {}
                            }
                        }
                    }
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                unsafe {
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

    pub struct SystemTray {
        hwnd_raw: isize,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl SystemTray {
        pub fn spawn(lang: UiLanguage) -> (Option<Self>, mpsc::UnboundedReceiver<TrayAction>) {
            let (tx, rx) = mpsc::unbounded_channel();
            if let Ok(mut g) = tray_tx().lock() {
                *g = Some(tx);
            }
            if let Ok(mut l) = TRAY_LANG.get_or_init(|| Mutex::new(lang)).lock() {
                *l = lang;
            }

            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Option<isize>>(1);
            let thread = std::thread::Builder::new()
                .name("relaydesk-win-tray".into())
                .spawn(move || unsafe {
                    let Ok(hmod) = GetModuleHandleW(PCWSTR::null()) else {
                        let _ = ready_tx.send(None);
                        return;
                    };
                    let hinst = HINSTANCE(hmod.0);
                    let class_name = w!("RelayDeskTrayWnd");
                    let wc = WNDCLASSW {
                        lpfnWndProc: Some(tray_wnd_proc),
                        hInstance: hinst,
                        lpszClassName: class_name,
                        ..Default::default()
                    };
                    let _ = RegisterClassW(&wc);

                    let Ok(hwnd) = CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        class_name,
                        w!("RelayDesk"),
                        WINDOW_STYLE(0),
                        0,
                        0,
                        0,
                        0,
                        None,
                        None,
                        Some(hinst),
                        None,
                    ) else {
                        let _ = ready_tx.send(None);
                        return;
                    };

                    let mut nid = NOTIFYICONDATAW {
                        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                        hWnd: hwnd,
                        uID: 1,
                        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
                        uCallbackMessage: WM_TRAY_ICON,
                        hIcon: LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
                        ..Default::default()
                    };
                    let tip: Vec<u16> = "RelayDesk".encode_utf16().collect();
                    let copy_len = tip.len().min(nid.szTip.len() - 1);
                    nid.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);

                    if !Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
                        let _ = DestroyWindow(hwnd);
                        let _ = ready_tx.send(None);
                        return;
                    }

                    let _ = ready_tx.send(Some(hwnd.0 as isize));

                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                });

            match thread {
                Ok(handle) => match ready_rx.recv() {
                    Ok(Some(hwnd_raw)) => (
                        Some(Self {
                            hwnd_raw,
                            thread: Some(handle),
                        }),
                        rx,
                    ),
                    _ => {
                        let _ = handle.join();
                        warn!("Windows system tray initialization failed");
                        (None, rx)
                    }
                },
                Err(e) => {
                    warn!(error = %e, "failed to spawn Windows tray thread");
                    (None, rx)
                }
            }
        }
    }

    impl Drop for SystemTray {
        fn drop(&mut self) {
            if let Ok(mut g) = tray_tx().lock() {
                *g = None;
            }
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
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
mod imp {
    use super::*;

    pub struct SystemTray;

    impl SystemTray {
        pub fn spawn(_lang: UiLanguage) -> (Option<Self>, mpsc::UnboundedReceiver<TrayAction>) {
            let (_tx, rx) = mpsc::unbounded_channel();
            (None, rx)
        }
    }
}

pub use imp::SystemTray;
