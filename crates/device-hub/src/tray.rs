//! タスクトレイ (通知領域) アイコン。
//!
//! 専用スレッドにメッセージ専用ウィンドウを持ち、Shell_NotifyIconW で
//! アイコンを出す。左クリック/ダブルクリックで「開く」、右クリックで
//! メニュー (電池残量 / 開く / 更新を確認 / 終了)。イベントは futures チャネルで
//! Shell へ渡す。メインアイコン画像は exe のリソース ID 1 (build.rs が埋め込む icon.ico)。
//!
//! 電池残量の一覧は `set_battery` で渡され、メインアイコンのツールチップと
//! メニューの先頭に表示する。加えて、接続中のデバイスごとに残量％と
//! 種類グリフ (キーボード / マウス / コントローラー) を描いた個別アイコンを出す。

use futures::channel::mpsc::UnboundedSender;

/// デバイスの種類 (個別アイコンのグリフ選択用)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconKind {
    Keyboard,
    Mouse,
    Controller,
    Other,
}

/// 電池残量の 1 行 (トレイのツールチップ・メニュー・個別アイコン用)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatteryEntry {
    /// デバイスを安定して識別するキー (個別アイコンの uID 割当に使う)。
    pub key: String,
    pub name: String,
    /// 残量 (0..=100)。不明なら None。
    pub percent: Option<u8>,
    /// 充電中か。
    pub charging: bool,
    /// 種類グリフ。
    pub kind: IconKind,
    /// 個別アイコンを表示するか (設定で OFF のデバイスは false)。
    pub show_icon: bool,
}

impl BatteryEntry {
    /// 低残量 (15% 未満・充電中でない)。
    pub fn low(&self) -> bool {
        !self.charging && self.percent.is_some_and(|p| p < 15)
    }

    /// メニュー / ツールチップ用の 1 行。
    pub fn line(&self) -> String {
        let mut s = match self.percent {
            Some(p) => format!("{}: {p}%", self.name),
            None => format!("{}: 残量不明", self.name),
        };
        if self.charging {
            s.push_str(" (充電中)");
        }
        if self.low() {
            s.push_str(" ⚠ 残量少");
        }
        s
    }

    /// 個別アイコンを出すべきか (表示設定 ON かつ残量が分かる)。
    pub fn wants_icon(&self) -> bool {
        self.show_icon && self.percent.is_some()
    }
}

/// キーから個別アイコンの uID 候補を作る (FNV-1a ハッシュ)。
/// メインアイコン (uID=1) と衝突しない範囲 (1000..101000) に収める。
pub fn icon_uid_candidate(key: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for b in key.as_bytes() {
        hash ^= *b as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    1000 + (hash % 100_000)
}

/// トレイアイコンからの操作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayEvent {
    /// ウィンドウを表示する。
    Show,
    /// アプリを終了する。
    Quit,
    /// 更新を確認する (トレイメニュー)。
    CheckUpdate,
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

/// トレイに表示する電池残量を更新する。
#[cfg(windows)]
pub fn set_battery(entries: Vec<BatteryEntry>) {
    imp::set_battery(entries)
}

#[cfg(not(windows))]
pub fn set_battery(_entries: Vec<BatteryEntry>) {}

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

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(percent: Option<u8>, show_icon: bool) -> BatteryEntry {
        BatteryEntry {
            key: "dev-1".into(),
            name: "Test".into(),
            percent,
            charging: false,
            kind: IconKind::Mouse,
            show_icon,
        }
    }

    #[test]
    fn uid_candidate_is_stable_and_avoids_main() {
        assert_eq!(icon_uid_candidate("k860"), icon_uid_candidate("k860"));
        assert_ne!(icon_uid_candidate("k860"), icon_uid_candidate("mx-ergo"));
        assert!(icon_uid_candidate("k860") >= 1000);
    }

    #[test]
    fn wants_icon_needs_percent_and_setting() {
        assert!(entry(Some(50), true).wants_icon());
        assert!(!entry(None, true).wants_icon());
        assert!(!entry(Some(50), false).wants_icon());
    }

    #[test]
    fn low_threshold() {
        assert!(entry(Some(14), true).low());
        assert!(!entry(Some(15), true).low());
        let mut charging = entry(Some(5), true);
        charging.charging = true;
        assert!(!charging.low());
    }
}

#[cfg(windows)]
mod imp {
    use super::{icon_uid_candidate, BatteryEntry, IconKind, Tray, TrayEvent};
    use futures::channel::mpsc::UnboundedSender;
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        CreateBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreatePen, CreateSolidBrush,
        DeleteDC, DeleteObject, DrawTextW, Ellipse, FillRect, GetDC, LineTo, MoveToEx,
        Rectangle, ReleaseDC, RoundRect, SelectObject, SetBkMode, SetTextColor, BITMAPINFO,
        BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, DT_CENTER, DT_SINGLELINE, DT_VCENTER,
        FW_BOLD, HBITMAP, HDC, PS_SOLID, TRANSPARENT,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
        NIM_SETVERSION, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
        DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos,
        GetMessageW, IsIconic, LoadIconW, PostMessageW, PostQuitMessage, RegisterClassExW,
        SetForegroundWindow, ShowWindow, TrackPopupMenu, TranslateMessage, HICON, HWND_MESSAGE,
        ICONINFO, IDI_APPLICATION, MF_DISABLED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG,
        SW_HIDE, SW_RESTORE, SW_SHOW, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_CONTEXTMENU, WM_DESTROY,
        WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_RBUTTONUP, WM_USER, WNDCLASSEXW,
    };

    /// アイコンのコールバックメッセージ。
    const WM_TRAY: u32 = WM_USER + 1;
    /// Drop から終了を伝えるメッセージ。
    const WM_APP_EXIT: u32 = WM_USER + 2;
    /// 電池残量の表示を更新するメッセージ。
    const WM_REFRESH_TIP: u32 = WM_USER + 3;
    const MENU_OPEN: usize = 1;
    const MENU_QUIT: usize = 2;
    const MENU_CHECK_UPDATE: usize = 3;
    const ICON_ID: u32 = 1;
    /// 個別アイコンの描画サイズ (高 DPI でも読めるよう 32px で描く)。
    const ICON_PX: i32 = 32;

    struct State {
        tx: UnboundedSender<TrayEvent>,
        msg_hwnd: isize,
    }

    /// 表示中の個別アイコン 1 つ分の状態 (差分判定と後始末用)。
    struct DeviceIcon {
        uid: u32,
        percent: u8,
        charging: bool,
        kind: IconKind,
        hicon: isize,
    }

    static STATE: Mutex<Option<State>> = Mutex::new(None);
    static BATTERY: Mutex<Vec<BatteryEntry>> = Mutex::new(Vec::new());
    static ICONS: LazyLock<Mutex<HashMap<String, DeviceIcon>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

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

    /// 電池残量の一覧からツールチップ文字列を作る (空なら "Device HUB")。
    fn tip_text(entries: &[BatteryEntry]) -> String {
        if entries.is_empty() {
            return "Device HUB".to_string();
        }
        let mut s = String::from("Device HUB");
        for e in entries {
            s.push('\n');
            s.push_str(&e.line());
        }
        s
    }

    /// szTip (128 u16、末尾 NUL 込み) に収まるよう切り詰めて書く。
    fn write_tip(data: &mut NOTIFYICONDATAW, text: &str) {
        let max = data.szTip.len().saturating_sub(1);
        let mut units = Vec::with_capacity(max);
        for ch in text.chars() {
            let mut buf = [0u16; 2];
            let enc = ch.encode_utf16(&mut buf);
            if units.len() + enc.len() > max {
                break;
            }
            units.extend_from_slice(enc);
        }
        for slot in data.szTip.iter_mut() {
            *slot = 0;
        }
        data.szTip[..units.len()].copy_from_slice(&units);
    }

    /// アイコンのツールチップと個別アイコンを現在の電池残量で更新する。
    unsafe fn refresh_tip(hwnd: HWND) {
        let entries = match BATTERY.lock() {
            Ok(entries) => entries.clone(),
            Err(_) => return,
        };
        let mut data = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: ICON_ID,
            uFlags: NIF_TIP,
            ..Default::default()
        };
        write_tip(&mut data, &tip_text(&entries));
        Shell_NotifyIconW(NIM_MODIFY, &data);
        sync_device_icons(hwnd, &entries);
    }

    /// 個別アイコン群を entries に合わせて追加・更新・削除する。
    /// 変化が無いアイコンは触らない (再描画しない)。
    unsafe fn sync_device_icons(hwnd: HWND, entries: &[BatteryEntry]) {
        let Ok(mut icons) = ICONS.lock() else {
            return;
        };
        // 消えたデバイスのアイコンを削除する。
        let wanted: Vec<&BatteryEntry> = entries.iter().filter(|e| e.wants_icon()).collect();
        let stale: Vec<String> = icons
            .keys()
            .filter(|k| !wanted.iter().any(|e| &e.key == *k))
            .cloned()
            .collect();
        for key in stale {
            if let Some(icon) = icons.remove(&key) {
                delete_notify_icon(hwnd, icon.uid);
                DestroyIcon(icon.hicon as HICON);
            }
        }
        for entry in wanted {
            let percent = entry.percent.unwrap_or(0);
            match icons.get(&entry.key) {
                Some(icon)
                    if icon.percent == percent
                        && icon.charging == entry.charging
                        && icon.kind == entry.kind =>
                {
                    // 変化なし: ツールチップだけ最新化する (名前変更等)。
                    let mut data = notify_data(hwnd, icon.uid, NIF_TIP);
                    write_tip(&mut data, &entry.line());
                    Shell_NotifyIconW(NIM_MODIFY, &data);
                }
                Some(_) => {
                    let uid = icons[&entry.key].uid;
                    let Some(hicon) = render_icon(entry) else {
                        continue;
                    };
                    let mut data = notify_data(hwnd, uid, NIF_ICON | NIF_TIP);
                    data.hIcon = hicon;
                    write_tip(&mut data, &entry.line());
                    if Shell_NotifyIconW(NIM_MODIFY, &data) != 0 {
                        let old = icons.insert(
                            entry.key.clone(),
                            DeviceIcon {
                                uid,
                                percent,
                                charging: entry.charging,
                                kind: entry.kind,
                                hicon: hicon as isize,
                            },
                        );
                        if let Some(old) = old {
                            DestroyIcon(old.hicon as HICON);
                        }
                    } else {
                        DestroyIcon(hicon);
                    }
                }
                None => {
                    let uid = assign_uid(&icons, &entry.key);
                    let Some(hicon) = render_icon(entry) else {
                        continue;
                    };
                    let mut data = notify_data(hwnd, uid, NIF_MESSAGE | NIF_ICON | NIF_TIP);
                    data.uCallbackMessage = WM_TRAY;
                    data.hIcon = hicon;
                    write_tip(&mut data, &entry.line());
                    if Shell_NotifyIconW(NIM_ADD, &data) != 0 {
                        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
                        Shell_NotifyIconW(NIM_SETVERSION, &data);
                        icons.insert(
                            entry.key.clone(),
                            DeviceIcon {
                                uid,
                                percent,
                                charging: entry.charging,
                                kind: entry.kind,
                                hicon: hicon as isize,
                            },
                        );
                    } else {
                        DestroyIcon(hicon);
                    }
                }
            }
        }
    }

    fn notify_data(hwnd: HWND, uid: u32, flags: u32) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: uid,
            uFlags: flags,
            ..Default::default()
        }
    }

    unsafe fn delete_notify_icon(hwnd: HWND, uid: u32) {
        let data = notify_data(hwnd, uid, 0);
        Shell_NotifyIconW(NIM_DELETE, &data);
    }

    /// キーのハッシュ候補から、表示中アイコンと衝突しない uID を選ぶ。
    fn assign_uid(icons: &HashMap<String, DeviceIcon>, key: &str) -> u32 {
        let mut uid = icon_uid_candidate(key);
        while uid == ICON_ID || icons.values().any(|i| i.uid == uid) {
            uid += 1;
        }
        uid
    }

    /// 状態色 (COLORREF = 0x00BBGGRR)。
    fn state_color(entry: &BatteryEntry) -> u32 {
        if entry.low() {
            0x005A_5AFF // 赤 (RGB 255,90,90)
        } else if entry.charging {
            0x008C_E66E // 緑 (RGB 110,230,140)
        } else {
            0x00FF_FFFF // 白
        }
    }

    /// 残量％と種類グリフを描いた HICON を作る。失敗したら None。
    unsafe fn render_icon(entry: &BatteryEntry) -> Option<HICON> {
        let percent = entry.percent?;
        let screen_dc = GetDC(std::ptr::null_mut());
        if screen_dc.is_null() {
            return None;
        }
        let dc = CreateCompatibleDC(screen_dc);
        ReleaseDC(std::ptr::null_mut(), screen_dc);
        if dc.is_null() {
            return None;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: ICON_PX,
                // 負の高さ = トップダウン DIB (左上原点)。
                biHeight: -ICON_PX,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let bitmap: HBITMAP = CreateDIBSection(
            dc,
            &bmi,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        if bitmap.is_null() || bits.is_null() {
            DeleteDC(dc);
            return None;
        }
        let old_bitmap = SelectObject(dc, bitmap as _);

        // 背景: ダークな角丸プレート (明暗どちらのタスクバーでも読めるように)。
        let bg_brush = CreateSolidBrush(0x0024_2020); // RGB(32,32,36)
        let full = RECT {
            left: 0,
            top: 0,
            right: ICON_PX,
            bottom: ICON_PX,
        };
        FillRect(dc, &full, bg_brush);
        DeleteObject(bg_brush as _);

        let color = state_color(entry);
        draw_glyph(dc, entry.kind, color, percent);

        // 残量数字 (下半分)。100 は 3 桁なので小さめに。
        let text = percent.to_string();
        let font_px = if percent >= 100 { 13 } else { 16 };
        let face = wide("Segoe UI");
        let font = CreateFontW(
            -font_px,
            0,
            0,
            0,
            FW_BOLD as i32,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            face.as_ptr(),
        );
        let old_font = SelectObject(dc, font as _);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, color);
        let mut text_rect = RECT {
            left: 0,
            top: 15,
            right: ICON_PX,
            bottom: ICON_PX,
        };
        let wide_text = wide(&text);
        DrawTextW(
            dc,
            wide_text.as_ptr(),
            -1,
            &mut text_rect,
            DT_CENTER | DT_SINGLELINE | DT_VCENTER,
        );
        SelectObject(dc, old_font);
        DeleteObject(font as _);

        // アルファを角丸形状で切り抜く (GDI 描画はアルファを書かないため)。
        let pixels = std::slice::from_raw_parts_mut(bits as *mut u32, (ICON_PX * ICON_PX) as usize);
        let radius = 7.0f32;
        for y in 0..ICON_PX {
            for x in 0..ICON_PX {
                let cx = (x as f32 + 0.5).clamp(radius, ICON_PX as f32 - radius);
                let cy = (y as f32 + 0.5).clamp(radius, ICON_PX as f32 - radius);
                let dx = x as f32 + 0.5 - cx;
                let dy = y as f32 + 0.5 - cy;
                let inside = dx * dx + dy * dy <= radius * radius;
                let idx = (y * ICON_PX + x) as usize;
                pixels[idx] = if inside {
                    pixels[idx] | 0xFF00_0000
                } else {
                    0
                };
            }
        }

        SelectObject(dc, old_bitmap);
        DeleteDC(dc);

        let mask = CreateBitmap(ICON_PX, ICON_PX, 1, 1, std::ptr::null());
        if mask.is_null() {
            DeleteObject(bitmap as _);
            return None;
        }
        let info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: bitmap,
        };
        let hicon = CreateIconIndirect(&info);
        DeleteObject(mask as _);
        DeleteObject(bitmap as _);
        if hicon.is_null() {
            None
        } else {
            Some(hicon)
        }
    }

    /// 上半分 (y=2..15) に種類グリフを線画で描く。
    unsafe fn draw_glyph(dc: HDC, kind: IconKind, color: u32, percent: u8) {
        let pen = CreatePen(PS_SOLID, 2, color);
        let old_pen = SelectObject(dc, pen as _);
        let null_brush = CreateSolidBrush(0x0024_2020);
        let old_brush = SelectObject(dc, null_brush as _);
        match kind {
            IconKind::Keyboard => {
                RoundRect(dc, 4, 3, 28, 14, 3, 3);
                // キーの点々 (2 行)。
                for row in 0..2 {
                    for col in 0..5 {
                        let x = 8 + col * 4;
                        let y = 6 + row * 4;
                        Ellipse(dc, x, y, x + 2, y + 2);
                    }
                }
            }
            IconKind::Mouse => {
                RoundRect(dc, 11, 2, 21, 15, 8, 8);
                MoveToEx(dc, 16, 2, std::ptr::null_mut());
                LineTo(dc, 16, 7);
            }
            IconKind::Controller => {
                RoundRect(dc, 3, 4, 29, 15, 7, 7);
                // 十字キー (左)。
                MoveToEx(dc, 9, 6, std::ptr::null_mut());
                LineTo(dc, 9, 13);
                MoveToEx(dc, 6, 9, std::ptr::null_mut());
                LineTo(dc, 13, 9);
                // ボタン (右の点 2 つ)。
                Ellipse(dc, 20, 6, 23, 9);
                Ellipse(dc, 24, 9, 27, 12);
            }
            IconKind::Other => {
                Rectangle(dc, 5, 4, 25, 14);
                Rectangle(dc, 25, 7, 28, 11);
                // 残量バー。
                let fill_brush = CreateSolidBrush(color);
                let w = (18 * percent as i32) / 100;
                let bar = RECT {
                    left: 7,
                    top: 6,
                    right: 7 + w,
                    bottom: 12,
                };
                FillRect(dc, &bar, fill_brush);
                DeleteObject(fill_brush as _);
            }
        }
        SelectObject(dc, old_brush);
        DeleteObject(null_brush as _);
        SelectObject(dc, old_pen);
        DeleteObject(pen as _);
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

    pub fn set_battery(entries: Vec<BatteryEntry>) {
        if let Ok(mut b) = BATTERY.lock() {
            *b = entries;
        }
        let msg_hwnd = STATE
            .lock()
            .ok()
            .and_then(|s| s.as_ref().map(|s| s.msg_hwnd))
            .unwrap_or(0);
        if msg_hwnd != 0 {
            unsafe {
                PostMessageW(msg_hwnd as HWND, WM_REFRESH_TIP, 0, 0);
            }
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
            *STATE.lock().unwrap() = Some(State {
                tx,
                msg_hwnd: hwnd as isize,
            });
            if !add_icon(hwnd) {
                *STATE.lock().unwrap() = None;
                DestroyWindow(hwnd);
                let _ = ready.send(false);
                return;
            }
            // 起動前に set_battery 済みなら個別アイコンも出す。
            refresh_tip(hwnd);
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
        let text = BATTERY
            .lock()
            .map(|b| tip_text(&b))
            .unwrap_or_else(|_| "Device HUB".to_string());
        write_tip(&mut data, &text);
        if Shell_NotifyIconW(NIM_ADD, &data) == 0 {
            return false;
        }
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        Shell_NotifyIconW(NIM_SETVERSION, &data) != 0
    }

    unsafe fn remove_icon(hwnd: HWND) {
        delete_notify_icon(hwnd, ICON_ID);
        if let Ok(mut icons) = ICONS.lock() {
            for (_, icon) in icons.drain() {
                delete_notify_icon(hwnd, icon.uid);
                DestroyIcon(icon.hicon as HICON);
            }
        }
    }

    unsafe fn show_menu(hwnd: HWND) {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        // 電池残量の一覧 (無ければ出さない)。
        let entries = BATTERY.lock().map(|b| b.clone()).unwrap_or_default();
        if !entries.is_empty() {
            for e in &entries {
                let line = wide(&e.line());
                // 見出し行は押せない装飾項目にする。
                AppendMenuW(
                    menu,
                    MF_STRING | MF_DISABLED | MF_GRAYED,
                    0,
                    line.as_ptr(),
                );
            }
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        }
        let open = wide("開く");
        let check = wide("更新を確認");
        let quit = wide("終了");
        AppendMenuW(menu, MF_STRING, MENU_OPEN, open.as_ptr());
        AppendMenuW(menu, MF_STRING, MENU_CHECK_UPDATE, check.as_ptr());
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
            MENU_CHECK_UPDATE => send_event(TrayEvent::CheckUpdate),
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
                // 個別アイコンも同じ扱い (左クリックで開く、右クリックでメニュー)。
                let event = (lparam & 0xFFFF) as u32;
                match event {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK => send_event(TrayEvent::Show),
                    WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
                    _ => {}
                }
                0
            }
            WM_REFRESH_TIP => {
                refresh_tip(hwnd);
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
