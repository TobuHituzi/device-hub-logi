//! Windows のスリープ復帰イベント検知。
//!
//! 隠しトップレベルウィンドウで `WM_POWERBROADCAST` を受け、復帰
//! (`PBT_APMRESUMEAUTOMATIC` / `PBT_APMRESUMESUSPEND`) のたびにチャネルへ
//! 通知する。これにより起床検知ポーリング (2 秒) を待たずに、復帰直後に
//! デバイスの再列挙・起床検知・揮発性設定 (ポインタ速度 / F-lock) の
//! 書き戻しを走らせられる。ポーリングはイベントが届かない環境向けの保険。

use futures::channel::mpsc::UnboundedReceiver;

/// 復帰通知の購読を始める。復帰のたびに `()` が届く。
/// Windows 以外では常に空のチャネルを返す。
pub fn start() -> Option<UnboundedReceiver<()>> {
    let (tx, rx) = futures::channel::mpsc::unbounded();
    #[cfg(windows)]
    {
        std::thread::Builder::new()
            .name("devhub-power".into())
            .spawn(move || win::run(tx))
            .ok()?;
    }
    #[cfg(not(windows))]
    {
        drop(tx);
    }
    Some(rx)
}

#[cfg(windows)]
mod win {
    use futures::channel::mpsc::UnboundedSender;
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassExW,
        TranslateMessage, MSG, WM_POWERBROADCAST, WNDCLASSEXW, WS_POPUP,
    };

    /// スリープからの自動復帰 (ユーザー操作なしの復帰も含む)。
    const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;
    /// スリープからの復帰 (ユーザー操作による復帰)。
    const PBT_APMRESUMESUSPEND: usize = 0x0007;

    static TX: OnceLock<UnboundedSender<()>> = OnceLock::new();

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_POWERBROADCAST
            && (wparam == PBT_APMRESUMEAUTOMATIC || wparam == PBT_APMRESUMESUSPEND)
        {
            if let Some(tx) = TX.get() {
                let _ = tx.unbounded_send(());
            }
            return 1; // TRUE: 処理済み
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    pub fn run(tx: UnboundedSender<()>) {
        let _ = TX.set(tx);
        unsafe {
            let class_name: Vec<u16> = "DeviceHubPowerNotify\0".encode_utf16().collect();
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: GetModuleHandleW(std::ptr::null()),
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
                hIconSm: std::ptr::null_mut(),
            };
            if RegisterClassExW(&wc) == 0 {
                return;
            }
            // WM_POWERBROADCAST はトップレベルウィンドウに届くため、
            // メッセージ専用 (HWND_MESSAGE) ではなく非表示のポップアップにする。
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                class_name.as_ptr(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                wc.hInstance,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                return;
            }
            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}
