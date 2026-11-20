//! タスクトレイ (通知領域) アイコン。
//!
//! 専用スレッドにメッセージ専用ウィンドウを持ち、Shell_NotifyIconW で
//! アイコンを出す。左クリック/ダブルクリックで「開く」、右クリックで
//! メニュー (開く/終了)。イベントは futures チャネルで Shell へ渡す。
//! アイコン画像は exe のリソース ID 1 (build.rs が埋め込む icon.ico)。

use futures::channel::mpsc::UnboundedSender;

/// トレイアイコンからの操作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    /// ウィンドウを表示する。
    Show,
    /// アプリを終了する。
    Quit,
}

/// 稼働中のトレイアイコン。Drop でアイコンを消してスレッドを終わらせる。
pub struct Tray {
    #[cfg(windows)]
    msg_hwnd: isize,
}

#[cfg(windows)]
pub fn start(main_hwnd: isize, tx: UnboundedSender<TrayEvent>) -> Option<Tray> {
    imp::start(main_hwnd, tx)
}

#[cfg(not(windows))]
pub fn start(_main_hwnd: isize, _tx: UnboundedSender<TrayEvent>) -> Option<Tray> {
    None
}

/// ウィンドウを表示して前面に出す。
#[cfg(windows)]
pub fn show_window(hwnd: isize) {
    imp::show_window(hwnd)
}

#[cfg(not(windows))]
pub fn show_window(_hwnd: isize) {}

/// ウィンドウを隠す (トレイ格納)。
#[cfg(windows)]
pub fn hide_window(hwnd: isize) {
    imp::hide_window(hwnd)
}

#[cfg(not(windows))]
pub fn hide_window(_hwnd: isize) {}

impl Drop for Tray {
    fn drop(&mut self) {
        #[cfg(windows)]
        imp::shutdown(self.msg_hwnd);
    }
}

#[cfg(windows)]
mod imp {
    use super::{Tray, TrayEvent};
    use futures::channel::mpsc::UnboundedSender;
    use std::sync::Mutex;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
        NIM_SETVERSION, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
        DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, IsIconic, LoadIconW,
        PostMessageW, PostQuitMessage, RegisterClassExW, SetForegroundWindow, ShowWindow, TrackPopupMenu,
        TranslateMessage, HWND_MESSAGE, IDI_APPLICATION, MF_STRING, MSG,
        SW_HIDE, SW_RESTORE, SW_SHOW, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_CONTEXTMENU,
        WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP, WM_USER, WNDCLASSEXW,
    };

    /// アイコンのコールバックメッセージ。
    const WM_TRAY: u32 = WM_USER + 1;
    /// Drop から終了を伝えるメッセージ。
    const WM_APP_EXIT: u32 = WM_USER + 2;
    const MENU_OPEN: usize = 1;
    const MENU_QUIT: usize = 2;
    const ICON_ID: u32 = 1;

    struct State {
        tx: UnboundedSender<TrayEvent>,
        msg_hwnd: isize,
    }

    static STATE: Mutex<Option<State>> = Mutex::new(None);

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn send_event(ev: TrayEvent) {
        if let Ok(state) = STATE.lock() {
            if let Some(state) = state.as_ref() {
                let _ = state.tx.unbounded_send(ev);
            }
        }
    }

    pub fn start(_main_hwnd: isize, tx: UnboundedSender<TrayEvent>) -> Option<Tray> {
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<bool>(1);
        std::thread::spawn(move || thread_main(tx, ready_tx));
        match ready_rx.recv() {
            Ok(true) => {
                let msg_hwnd = STATE
                    .lock()
                    .ok()
                    .and_then(|s| s.as_ref().map(|s| s.msg_hwnd))
                    .unwrap_or(0);
                Some(Tray { msg_hwnd })
            }
            _ => None,
        }
    }

    pub fn shutdown(msg_hwnd: isize) {
        if msg_hwnd != 0 {
            unsafe {
                PostMessageW(msg_hwnd as HWND, WM_APP_EXIT, 0, 0);
            }
        }
    }

    pub fn show_window(hwnd: isize) {
        if hwnd == 0 {
            return;
        }
        unsafe {
            let h = hwnd as HWND;
            if IsIconic(h) != 0 {
                ShowWindow(h, SW_RESTORE);
            } else {
                ShowWindow(h, SW_SHOW);
            }
            SetForegroundWindow(h);
        }
    }

    pub fn hide_window(hwnd: isize) {
        if hwnd != 0 {
            unsafe {
                ShowWindow(hwnd as HWND, SW_HIDE);
            }
        }
    }

    fn thread_main(tx: UnboundedSender<TrayEvent>, ready: std::sync::mpsc::SyncSender<bool>) {
        unsafe {
            let hinstance = GetModuleHandleW(std::ptr::null());
            let class_name = wide("DeviceHubTrayWindow");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: hinstance,
                lpszClassName: class_name.as_ptr(),
                ..Default::default()
            };
            // 既に登録済みならエラーになるが、そのまま使えるので無視する。
            RegisterClassExW(&wc);
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                std::ptr::null(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                let _ = ready.send(false);
                return;
            }
            *STATE.lock().unwrap() = Some(State { tx, msg_hwnd: hwnd as isize });
            if !add_icon(hwnd) {
                *STATE.lock().unwrap() = None;
                DestroyWindow(hwnd);
                let _ = ready.send(false);
                return;
            }
            let _ = ready.send(true);
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            *STATE.lock().unwrap() = None;
        }
    }

    // `1 as *const u16` はポインタではなくリソース ID (MAKEINTRESOURCEW 相当)。
    #[allow(clippy::manual_dangling_ptr)]
    unsafe fn add_icon(hwnd: HWND) -> bool {
        let hinstance = GetModuleHandleW(std::ptr::null());
        // exe のリソース ID 1 = build.rs が埋め込んだ icon.ico。
        let mut icon = LoadIconW(hinstance, 1 as *const u16);
        if icon.is_null() {
            icon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION);
        }
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: icon,
            ..Default::default()
        };
        let tip = wide("Device HUB");
        let n = tip.len().min(data.szTip.len());
        data.szTip[..n].copy_from_slice(&tip[..n]);
        if Shell_NotifyIconW(NIM_ADD, &data) == 0 {
            return false;
        }
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        Shell_NotifyIconW(NIM_SETVERSION, &data) != 0
    }

    unsafe fn remove_icon(hwnd: HWND) {
        let data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: ICON_ID,
            ..Default::default()
        };
        Shell_NotifyIconW(NIM_DELETE, &data);
    }

    unsafe fn show_menu(hwnd: HWND) {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let open = wide("開く");
        let quit = wide("終了");
        AppendMenuW(menu, MF_STRING, MENU_OPEN, open.as_ptr());
        AppendMenuW(menu, MF_STRING, MENU_QUIT, quit.as_ptr());
        let mut pt = POINT::default();
        GetCursorPos(&mut pt);
        // メニューを出した窓を前面にしないと、余所をクリックしたときに閉じない。
        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            0,
            hwnd,
            std::ptr::null(),
        );
        DestroyMenu(menu);
        match cmd as usize {
            MENU_OPEN => send_event(TrayEvent::Show),
            MENU_QUIT => send_event(TrayEvent::Quit),
            _ => {}
        }
    }

    unsafe extern "system" fn wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TRAY => {
                // VERSION_4 ではマウスイベントが lParam の下位ワードに入る。
                let event = (lparam & 0xFFFF) as u32;
                match event {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK => send_event(TrayEvent::Show),
                    WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                    _ => {}
                }
                0
            }
            WM_APP_EXIT => {
                remove_icon(hwnd);
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}
