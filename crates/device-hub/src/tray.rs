//! タスクトレイ (通知領域) アイコン。
//!
//! 専用スレッドにメッセージ専用ウィンドウを持ち、Shell_NotifyIconW で
//! アイコンを出す。左クリック/ダブルクリックで「開く」、右クリックで
//! メニュー (電池残量 / 開く / 更新を確認 / 終了)。イベントは futures チャネルで
//! Shell へ渡す。メインアイコン画像は exe のリソース ID 1 (build.rs が埋め込む icon.ico)。
//!
//! 電池残量の一覧は `set_battery` で渡され、メインアイコンのツールチップと
//! メニューの先頭に表示する。加えて表示方式に応じて、タスクバー内の
//! ストリップ (通知領域の左隣に「種類グリフ 残量%」を横並び、既定) か、
//! デバイスごとの個別トレイアイコンを出す。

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
    /// スリープ中か (ストリップでは薄く表示する)。
    pub asleep: bool,
    /// ロックキー状態 (対応キーボードのみ Some)。
    pub locks: Option<devhub_core::LockKeys>,
}

/// 電池残量の表示方式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DisplayMode {
    /// タスクバー内のストリップ表示 (既定)。
    #[default]
    Strip,
    /// デバイスごとの個別トレイアイコン。
    Icons,
    /// 残量表示なし (メインアイコンのツールチップ / メニューのみ)。
    None,
}

impl DisplayMode {
    /// prefs の文字列から変換する (未知の値は既定のストリップ)。
    pub fn from_pref(s: &str) -> Self {
        match s {
            "icons" => DisplayMode::Icons,
            "none" => DisplayMode::None,
            _ => DisplayMode::Strip,
        }
    }

    /// prefs へ保存する文字列。
    pub fn as_pref(&self) -> &'static str {
        match self {
            DisplayMode::Strip => "strip",
            DisplayMode::Icons => "icons",
            DisplayMode::None => "none",
        }
    }
}

/// ストリップに収まるアイテム数を決める純粋関数。
/// 戻り値は (表示する件数, 省略する件数)。収まらない場合は
/// 省略表示 (「+n」) の幅を確保したうえで入るだけ表示する。
pub fn strip_visible_count(
    widths: &[i32],
    overflow_width: i32,
    max_width: i32,
    gap: i32,
    padding: i32,
) -> (usize, usize) {
    let total = |n: usize, overflow: bool| -> i32 {
        let parts = n + usize::from(overflow);
        if parts == 0 {
            return padding * 2;
        }
        padding * 2
            + widths[..n].iter().sum::<i32>()
            + if overflow { overflow_width } else { 0 }
            + gap * (parts as i32 - 1)
    };
    if total(widths.len(), false) <= max_width {
        return (widths.len(), 0);
    }
    let mut visible = 0;
    while visible < widths.len() && total(visible + 1, true) <= max_width {
        visible += 1;
    }
    (visible, widths.len() - visible)
}

/// ストリップ表示用のロックキー文字列 (ON のキーだけ空白区切り)。
pub fn lock_label(locks: Option<devhub_core::LockKeys>) -> String {
    let Some(l) = locks else {
        return String::new();
    };
    let mut parts = Vec::new();
    if l.caps {
        parts.push("Caps");
    }
    if l.num {
        parts.push("Num");
    }
    if l.scroll {
        parts.push("Scr");
    }
    parts.join(" ")
}

impl BatteryEntry {
    /// 低残量 (15% 以下・充電中でない)。
    pub fn low(&self) -> bool {
        !self.charging && self.percent.is_some_and(|p| p <= 15)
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
        if let Some(l) = self.locks {
            let mut names = Vec::new();
            if l.caps {
                names.push("Caps");
            }
            if l.num {
                names.push("Num");
            }
            if l.scroll {
                names.push("Scroll");
            }
            if names.is_empty() {
                s.push_str(" (ロック: なし)");
            } else {
                s.push_str(&format!(" (ロック: {})", names.join("・")));
            }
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
pub fn set_battery(entries: Vec<BatteryEntry>, mode: DisplayMode, pill: bool) {
    imp::set_battery(entries, mode, pill)
}

#[cfg(not(windows))]
pub fn set_battery(_entries: Vec<BatteryEntry>, _mode: DisplayMode, _pill: bool) {}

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
            asleep: false,
            locks: None,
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
        assert!(entry(Some(15), true).low());
        assert!(!entry(Some(16), true).low());
        let mut charging = entry(Some(5), true);
        charging.charging = true;
        assert!(!charging.low());
    }

    #[test]
    fn display_mode_parse() {
        assert_eq!(DisplayMode::from_pref("strip"), DisplayMode::Strip);
        assert_eq!(DisplayMode::from_pref("icons"), DisplayMode::Icons);
        assert_eq!(DisplayMode::from_pref("none"), DisplayMode::None);
        assert_eq!(DisplayMode::from_pref("bogus"), DisplayMode::Strip);
        assert_eq!(DisplayMode::default(), DisplayMode::Strip);
    }

    #[test]
    fn strip_overflow_selection() {
        // 全部入る。
        assert_eq!(strip_visible_count(&[50, 50], 20, 200, 16, 8), (2, 0));
        // 3 件目は省略表示込みでも入らない。
        assert_eq!(strip_visible_count(&[50, 50, 50], 20, 150, 16, 8), (1, 2));
        // 1 件も入らなければ省略表示のみ。
        assert_eq!(strip_visible_count(&[500], 20, 100, 16, 8), (0, 1));
        assert_eq!(strip_visible_count(&[], 20, 100, 16, 8), (0, 0));
    }

    #[test]
    fn lock_label_and_line() {
        use devhub_core::LockKeys;
        assert_eq!(lock_label(None), "");
        assert_eq!(lock_label(Some(LockKeys::default())), "");
        assert_eq!(
            lock_label(Some(LockKeys {
                num: true,
                caps: false,
                scroll: false,
            })),
            "Num"
        );
        assert_eq!(
            lock_label(Some(LockKeys {
                num: true,
                caps: true,
                scroll: true,
            })),
            "Caps Num Scr"
        );

        let mut e = entry(Some(80), true);
        e.locks = Some(LockKeys::default());
        assert_eq!(e.line(), "Test: 80% (ロック: なし)");
        e.locks = Some(LockKeys {
            num: true,
            caps: true,
            scroll: false,
        });
        assert_eq!(e.line(), "Test: 80% (ロック: Caps・Num)");
    }
}

#[cfg(windows)]
mod imp {
    use super::{icon_uid_candidate, BatteryEntry, DisplayMode, IconKind, Tray, TrayEvent};
    use futures::channel::mpsc::UnboundedSender;
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{
        CreateBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreatePen,
        CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, Ellipse, FillRect, GetDC, LineTo,
        MoveToEx, Rectangle, ReleaseDC, RoundRect, SelectObject, SetBkMode, SetTextColor,
        BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, DT_CENTER, DT_SINGLELINE, DT_VCENTER,
        FW_BOLD, HBITMAP, HDC, PS_SOLID, TRANSPARENT,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
        NIM_SETVERSION, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
        IsIconic, LoadIconW, PostMessageW, PostQuitMessage, RegisterClassExW, SetForegroundWindow,
        ShowWindow, TrackPopupMenu, TranslateMessage, HICON, HWND_MESSAGE, ICONINFO,
        IDI_APPLICATION, MF_DISABLED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, SW_HIDE, SW_RESTORE,
        SW_SHOW, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK,
        WM_LBUTTONUP, WM_RBUTTONUP, WM_USER, WNDCLASSEXW,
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
        match display_mode().0 {
            DisplayMode::Strip => {
                clear_device_icons(hwnd);
                update_strip();
            }
            DisplayMode::Icons => {
                hide_strip();
                sync_device_icons(hwnd, &entries);
            }
            DisplayMode::None => {
                hide_strip();
                clear_device_icons(hwnd);
            }
        }
    }

    /// ストリップを隠す (個別アイコン / なし表示への切替時)。
    unsafe fn hide_strip() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{IsWindowVisible, ShowWindow, SW_HIDE};
        let strip = STRIP_HWND.load(std::sync::atomic::Ordering::SeqCst) as HWND;
        if !strip.is_null() && IsWindowVisible(strip) != 0 {
            ShowWindow(strip, SW_HIDE);
        }
        if let Ok(mut sig) = STRIP_SIG.lock() {
            *sig = 0;
        }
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
        let bitmap: HBITMAP =
            CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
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
                pixels[idx] = if inside { pixels[idx] | 0xFF00_0000 } else { 0 };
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

    pub fn set_battery(entries: Vec<BatteryEntry>, mode: DisplayMode, pill: bool) {
        if let Ok(mut b) = BATTERY.lock() {
            *b = entries;
        }
        if let Ok(mut d) = DISPLAY.lock() {
            *d = (mode, pill);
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
            // 起動前に set_battery 済みなら残量表示も出す。
            refresh_tip(hwnd);
            // Explorer 再起動の検知と、ストリップの定期追従
            // (タスクバー移動 / テーマ / DPI / 全画面) 用タイマー。
            let taskbar_created = wide("TaskbarCreated");
            TASKBAR_CREATED.store(
                windows_sys::Win32::UI::WindowsAndMessaging::RegisterWindowMessageW(
                    taskbar_created.as_ptr(),
                ),
                std::sync::atomic::Ordering::SeqCst,
            );
            windows_sys::Win32::UI::WindowsAndMessaging::SetTimer(hwnd, TIMER_ID, 1000, None);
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
        windows_sys::Win32::UI::WindowsAndMessaging::KillTimer(hwnd, TIMER_ID);
        hide_strip();
        let strip = STRIP_HWND.swap(0, std::sync::atomic::Ordering::SeqCst) as HWND;
        if !strip.is_null() {
            DestroyWindow(strip);
        }
        let tip = TOOLTIP_HWND.swap(0, std::sync::atomic::Ordering::SeqCst) as HWND;
        if !tip.is_null() {
            DestroyWindow(tip);
        }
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
                AppendMenuW(menu, MF_STRING | MF_DISABLED | MF_GRAYED, 0, line.as_ptr());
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
            WM_TIMER_MSG => {
                // ストリップの位置 / テーマ / 全画面追従 (無変化なら再描画しない)。
                if display_mode().0 == DisplayMode::Strip {
                    update_strip();
                }
                0
            }
            WM_SETTINGCHANGE_MSG | WM_THEMECHANGED_MSG | WM_DISPLAYCHANGE_MSG => {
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
            _ => {
                // Explorer 再起動: アイコンとストリップを出し直す。
                let created = TASKBAR_CREATED.load(std::sync::atomic::Ordering::SeqCst);
                if created != 0 && msg == created {
                    if let Ok(mut icons) = ICONS.lock() {
                        for (_, icon) in icons.drain() {
                            DestroyIcon(icon.hicon as HICON);
                        }
                    }
                    if let Ok(mut sig) = STRIP_SIG.lock() {
                        *sig = 0;
                    }
                    add_icon(hwnd);
                    refresh_tip(hwnd);
                    return 0;
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
    }

    // ==================================================================
    // タスクバーストリップ (電池残量の横並び表示)
    //
    // Shell_TrayWnd (プライマリモニタのタスクバー) の通知領域
    // (TrayNotifyWnd = 時計・トレイアイコン) の左隣に、レイヤード
    // ウィンドウを重ねて「種類グリフ 残量%」をデバイスごとに並べる。
    // 背景は透明でタスクバーの質感が透ける。描画は黒背景・白背景の
    // 2 パスでアルファを復元する方式 (GDI テキストの AA を保つため)。
    // ==================================================================

    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};

    const WM_TIMER_MSG: u32 = 0x0113;
    const WM_MOUSEMOVE_MSG: u32 = 0x0200;
    const WM_MOUSELEAVE_MSG: u32 = 0x02A3;
    const WM_SETTINGCHANGE_MSG: u32 = 0x001A;
    const WM_THEMECHANGED_MSG: u32 = 0x031A;
    const WM_DISPLAYCHANGE_MSG: u32 = 0x007E;
    const TIMER_ID: usize = 1;

    static DISPLAY: Mutex<(DisplayMode, bool)> = Mutex::new((DisplayMode::Strip, false));
    static STRIP_HWND: AtomicIsize = AtomicIsize::new(0);
    static STRIP_HOVER: AtomicBool = AtomicBool::new(false);
    static STRIP_SIG: Mutex<u64> = Mutex::new(0);
    static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
    static TOOLTIP_HWND: AtomicIsize = AtomicIsize::new(0);
    static TOOLTIP_TEXT: Mutex<Vec<u16>> = Mutex::new(Vec::new());
    static ICON_FONT: Mutex<Option<Option<String>>> = Mutex::new(None);
    static TEXT_FONT: Mutex<Option<Option<String>>> = Mutex::new(None);

    fn display_mode() -> (DisplayMode, bool) {
        DISPLAY
            .lock()
            .map(|d| *d)
            .unwrap_or((DisplayMode::Strip, false))
    }

    /// epx (96dpi 基準) を実ピクセルへ。
    fn epx(v: f32, scale: f32) -> i32 {
        (v * scale).round() as i32
    }

    fn colorref(r: u8, g: u8, b: u8) -> u32 {
        r as u32 | ((g as u32) << 8) | ((b as u32) << 16)
    }

    struct Palette {
        fg: (u8, u8, u8),
        dim: (u8, u8, u8),
        red: (u8, u8, u8),
        green: (u8, u8, u8),
        /// ホバー / ピルの半透明背景 (RGB, alpha)。
        hover: ((u8, u8, u8), u8),
        pill: ((u8, u8, u8), u8),
    }

    fn palette(light: bool) -> Palette {
        if light {
            Palette {
                fg: (27, 27, 27),
                dim: (110, 110, 110),
                red: (197, 15, 31),
                green: (15, 123, 15),
                hover: ((0, 0, 0), 18),
                pill: ((0, 0, 0), 26),
            }
        } else {
            Palette {
                fg: (255, 255, 255),
                dim: (160, 160, 160),
                red: (255, 107, 107),
                green: (108, 203, 95),
                hover: ((255, 255, 255), 26),
                pill: ((255, 255, 255), 36),
            }
        }
    }

    /// システムテーマ (タスクバー側) がライトか。取得失敗時はダーク扱い。
    unsafe fn system_light_theme() -> bool {
        use windows_sys::Win32::System::Registry::{
            RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD,
        };
        let sub = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
        let name = wide("SystemUsesLightTheme");
        let mut value: u32 = 0;
        let mut size: u32 = 4;
        let rc = RegGetValueW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            &mut value as *mut u32 as *mut std::ffi::c_void,
            &mut size,
        );
        rc == 0 && value != 0
    }

    unsafe extern "system" fn font_enum_proc(
        _lf: *const windows_sys::Win32::Graphics::Gdi::LOGFONTW,
        _tm: *const windows_sys::Win32::Graphics::Gdi::TEXTMETRICW,
        _font_type: u32,
        lparam: LPARAM,
    ) -> i32 {
        // 見つかった印を立てて列挙を止める。
        *(lparam as *mut bool) = true;
        0
    }

    /// フォントファミリーが実在するか (フォールバック置換を避けるため)。
    unsafe fn font_exists(face: &str) -> bool {
        use windows_sys::Win32::Graphics::Gdi::{EnumFontFamiliesExW, DEFAULT_CHARSET, LOGFONTW};
        let dc = GetDC(std::ptr::null_mut());
        if dc.is_null() {
            return false;
        }
        let mut lf = LOGFONTW {
            lfCharSet: DEFAULT_CHARSET as u8,
            ..Default::default()
        };
        for (i, u) in face.encode_utf16().take(31).enumerate() {
            lf.lfFaceName[i] = u;
        }
        let mut found = false;
        EnumFontFamiliesExW(
            dc,
            &lf,
            Some(font_enum_proc),
            &mut found as *mut bool as LPARAM,
            0,
        );
        ReleaseDC(std::ptr::null_mut(), dc);
        found
    }

    /// アイコンフォント名 (Fluent -> MDL2 -> なし=自前描画)。
    fn icon_font() -> Option<String> {
        if let Ok(mut cache) = ICON_FONT.lock() {
            if cache.is_none() {
                *cache = Some(unsafe {
                    if font_exists("Segoe Fluent Icons") {
                        Some("Segoe Fluent Icons".to_string())
                    } else if font_exists("Segoe MDL2 Assets") {
                        Some("Segoe MDL2 Assets".to_string())
                    } else {
                        None
                    }
                });
            }
            return cache.as_ref().unwrap().clone();
        }
        None
    }

    /// 数字フォント名 (Segoe UI Variable Text -> Segoe UI)。
    fn text_font() -> String {
        if let Ok(mut cache) = TEXT_FONT.lock() {
            if cache.is_none() {
                *cache = Some(Some(unsafe {
                    if font_exists("Segoe UI Variable Text") {
                        "Segoe UI Variable Text".to_string()
                    } else {
                        "Segoe UI".to_string()
                    }
                }));
            }
            if let Some(Some(name)) = cache.as_ref() {
                return name.clone();
            }
        }
        "Segoe UI".to_string()
    }

    unsafe fn make_font(
        face: &str,
        px: i32,
        weight: i32,
    ) -> windows_sys::Win32::Graphics::Gdi::HFONT {
        use windows_sys::Win32::Graphics::Gdi::ANTIALIASED_QUALITY;
        let face_w = wide(face);
        CreateFontW(
            -px.max(1),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            0,
            0,
            0,
            ANTIALIASED_QUALITY as u32,
            0,
            face_w.as_ptr(),
        )
    }

    unsafe fn text_width(dc: HDC, text: &str) -> i32 {
        use windows_sys::Win32::Foundation::SIZE;
        use windows_sys::Win32::Graphics::Gdi::GetTextExtentPoint32W;
        let w: Vec<u16> = text.encode_utf16().collect();
        let mut size = SIZE::default();
        if GetTextExtentPoint32W(dc, w.as_ptr(), w.len() as i32, &mut size) != 0 {
            size.cx
        } else {
            0
        }
    }

    /// 等幅数字のセル幅 (0-9 の最大幅)。
    unsafe fn digit_cell(dc: HDC) -> i32 {
        (0..=9)
            .map(|d| text_width(dc, &d.to_string()))
            .max()
            .unwrap_or(0)
    }

    /// 「123%」の表示幅 (等幅数字)。
    fn percent_width(cell: i32, pct_w: i32, percent: u8) -> i32 {
        let digits = if percent >= 100 {
            3
        } else if percent >= 10 {
            2
        } else {
            1
        };
        digits * cell + pct_w
    }

    fn glyph_codepoint(kind: IconKind) -> char {
        match kind {
            IconKind::Keyboard => '\u{E765}',   // KeyboardClassic
            IconKind::Mouse => '\u{E744}',      // ResizeMouseMedium
            IconKind::Controller => '\u{E7FC}', // Game
            IconKind::Other => '\u{E83F}',      // Battery 系
        }
    }

    /// 充電マーク (⚡相当 / 満充電チェック)。表示不要なら None。
    fn charge_mark(entry: &BatteryEntry) -> Option<char> {
        if !entry.charging {
            return None;
        }
        if entry.percent.is_some_and(|p| p >= 100) {
            Some('\u{E73E}') // CheckMark
        } else {
            Some('\u{E945}') // LightningBolt
        }
    }

    struct StripItem {
        entry: BatteryEntry,
        /// アイテム全体の幅 (ピル余白込み、横並び時)。
        width: i32,
    }

    struct StripLayout {
        vertical: bool,
        width: i32,
        height: i32,
        x: i32,
        y: i32,
        /// 表示するアイテムと、その左上座標 (ウィンドウ内)。
        placed: Vec<(StripItem, i32, i32)>,
        overflow: usize,
        overflow_pos: (i32, i32),
        overflow_w: i32,
    }

    /// ストリップのレイアウトを計算する。表示できない場合は None。
    unsafe fn strip_layout(entries: &[BatteryEntry], pill: bool) -> Option<StripLayout> {
        use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            FindWindowExW, FindWindowW, GetWindowRect,
        };
        let tray_class = wide("Shell_TrayWnd");
        let tray = FindWindowW(tray_class.as_ptr(), std::ptr::null());
        if tray.is_null() {
            return None;
        }
        let mut tray_rect = RECT::default();
        if GetWindowRect(tray, &mut tray_rect) == 0 {
            return None;
        }
        let notify_class = wide("TrayNotifyWnd");
        let notify = FindWindowExW(
            tray,
            std::ptr::null_mut(),
            notify_class.as_ptr(),
            std::ptr::null(),
        );
        let mut notify_rect = tray_rect;
        if !notify.is_null() {
            let _ = GetWindowRect(notify, &mut notify_rect);
        }
        if is_fullscreen(tray, &tray_rect) {
            return None;
        }
        let dpi = GetDpiForWindow(tray);
        let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
        let tray_w = tray_rect.right - tray_rect.left;
        let tray_h = tray_rect.bottom - tray_rect.top;
        let vertical = tray_h > tray_w;

        // 測定用 DC とフォント。
        let screen_dc = GetDC(std::ptr::null_mut());
        if screen_dc.is_null() {
            return None;
        }
        let dc = CreateCompatibleDC(screen_dc);
        ReleaseDC(std::ptr::null_mut(), screen_dc);
        if dc.is_null() {
            return None;
        }
        let num_font = make_font(&text_font(), epx(12.0, scale), FW_BOLD as i32);
        let old_font = SelectObject(dc, num_font as _);
        let cell = digit_cell(dc);
        let pct_w = text_width(dc, "%");
        let overflow_label_w = |n: usize| text_width(dc, &format!("+{n}"));

        let glyph_w = epx(16.0, scale);
        let gap_gn = epx(4.0, scale);
        let gap_dev = epx(16.0, scale);
        let pad = epx(8.0, scale);
        let pill_pad = if pill { epx(8.0, scale) } else { 0 };
        let bolt_w = epx(12.0, scale) + epx(2.0, scale);

        let mut items: Vec<StripItem> = Vec::new();
        for entry in entries {
            let percent = entry.percent.unwrap_or(0);
            let mut w = glyph_w + gap_gn + percent_width(cell, pct_w, percent);
            if charge_mark(entry).is_some() {
                w += bolt_w;
            }
            let lock_text = super::lock_label(entry.locks);
            if !lock_text.is_empty() {
                w += epx(6.0, scale) + text_width(dc, &lock_text);
            }
            w += pill_pad * 2;
            items.push(StripItem {
                entry: entry.clone(),
                width: w,
            });
        }

        let layout = if !vertical {
            // 使える幅: 通知領域の左端まで。タスクバーボタン用に予約を残す。
            let avail = notify_rect.left - tray_rect.left;
            let max_w = (avail - epx(240.0, scale))
                .max(epx(96.0, scale))
                .min(avail - epx(8.0, scale));
            if max_w < epx(48.0, scale) {
                SelectObject(dc, old_font);
                DeleteObject(num_font as _);
                DeleteDC(dc);
                return None;
            }
            let widths: Vec<i32> = items.iter().map(|i| i.width).collect();
            // 省略表示の幅は桁数で変わるので、まず全件入りを試し、
            // 入らなければ「+n」込みで再計算する (n は最大でも件数)。
            let (visible, overflow) = super::strip_visible_count(
                &widths,
                overflow_label_w(items.len()),
                max_w,
                gap_dev,
                pad,
            );
            let overflow_w = if overflow > 0 {
                overflow_label_w(overflow)
            } else {
                0
            };
            let shown_w: i32 = widths[..visible].iter().sum();
            let parts = visible + usize::from(overflow > 0);
            let content = shown_w + overflow_w + gap_dev * (parts.saturating_sub(1) as i32);
            let width = pad * 2 + content;
            let height = tray_h.min(epx(40.0, scale)).max(epx(28.0, scale));
            let x = notify_rect.left - epx(4.0, scale) - width;
            let y = tray_rect.top + (tray_h - height) / 2;
            let mut placed = Vec::new();
            let mut cx = pad;
            for item in items.into_iter().take(visible) {
                placed.push((item, cx, 0));
                cx += placed.last().unwrap().0.width + gap_dev;
            }
            StripLayout {
                vertical,
                width,
                height,
                x,
                y,
                placed,
                overflow,
                overflow_pos: (cx, 0),
                overflow_w,
            }
        } else {
            // 縦タスクバー: アイテムを縦に積む。
            let row_h = epx(28.0, scale);
            let avail = notify_rect.top - tray_rect.top;
            let max_h = (avail - epx(240.0, scale))
                .max(epx(96.0, scale))
                .min(avail - epx(8.0, scale));
            if max_h < epx(48.0, scale) {
                SelectObject(dc, old_font);
                DeleteObject(num_font as _);
                DeleteDC(dc);
                return None;
            }
            let heights = vec![row_h; items.len()];
            let (visible, overflow) =
                super::strip_visible_count(&heights, row_h, max_h, epx(4.0, scale), pad);
            let parts = visible + usize::from(overflow > 0);
            let height =
                pad * 2 + row_h * parts as i32 + epx(4.0, scale) * (parts.saturating_sub(1) as i32);
            let width = tray_w.min(epx(72.0, scale)).max(epx(56.0, scale));
            let x = tray_rect.left + (tray_w - width) / 2;
            let y = notify_rect.top - epx(4.0, scale) - height;
            let mut placed = Vec::new();
            let mut cy = pad;
            for item in items.into_iter().take(visible) {
                placed.push((item, 0, cy));
                cy += row_h + epx(4.0, scale);
            }
            StripLayout {
                vertical,
                width,
                height,
                x,
                y,
                placed,
                overflow,
                overflow_pos: (0, cy),
                overflow_w: width,
            }
        };
        SelectObject(dc, old_font);
        DeleteObject(num_font as _);
        DeleteDC(dc);
        Some(layout)
    }

    /// 前面ウィンドウがタスクバーのモニタ全体を覆っているか (全画面)。
    unsafe fn is_fullscreen(tray: HWND, tray_rect: &RECT) -> bool {
        use windows_sys::Win32::Graphics::Gdi::{
            GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetDesktopWindow, GetForegroundWindow, GetShellWindow, GetWindowRect, IsWindowVisible,
        };
        let fg = GetForegroundWindow();
        if fg.is_null() || fg == tray || IsWindowVisible(fg) == 0 {
            return false;
        }
        if fg == GetDesktopWindow() || fg == GetShellWindow() {
            return false;
        }
        let strip = STRIP_HWND.load(Ordering::SeqCst) as HWND;
        if fg == strip {
            return false;
        }
        let monitor = MonitorFromWindow(tray, MONITOR_DEFAULTTONEAREST);
        if monitor.is_null() {
            return false;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return false;
        }
        let mut fg_rect = RECT::default();
        if GetWindowRect(fg, &mut fg_rect) == 0 {
            return false;
        }
        let _ = tray_rect;
        fg_rect.left <= info.rcMonitor.left
            && fg_rect.top <= info.rcMonitor.top
            && fg_rect.right >= info.rcMonitor.right
            && fg_rect.bottom >= info.rcMonitor.bottom
    }

    /// 角丸矩形の内側か (半透明シェイプのマスク用)。
    fn in_rounded_rect(x: i32, y: i32, rect: &RECT, radius: f32) -> bool {
        if x < rect.left || x >= rect.right || y < rect.top || y >= rect.bottom {
            return false;
        }
        let r = radius
            .min((rect.right - rect.left) as f32 / 2.0)
            .min((rect.bottom - rect.top) as f32 / 2.0);
        let cx = (x as f32 + 0.5).clamp(rect.left as f32 + r, rect.right as f32 - r);
        let cy = (y as f32 + 0.5).clamp(rect.top as f32 + r, rect.bottom as f32 - r);
        let dx = x as f32 + 0.5 - cx;
        let dy = y as f32 + 0.5 - cy;
        dx * dx + dy * dy <= r * r
    }

    /// アイテム 1 件を描く (bg パス共通)。
    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_strip_item(
        dc: HDC,
        item: &StripItem,
        ox: i32,
        oy: i32,
        row_h: i32,
        scale: f32,
        pal: &Palette,
        pill: bool,
        icon_face: &Option<String>,
        glyph_font: windows_sys::Win32::Graphics::Gdi::HFONT,
        num_font: windows_sys::Win32::Graphics::Gdi::HFONT,
        bolt_font: windows_sys::Win32::Graphics::Gdi::HFONT,
    ) {
        let entry = &item.entry;
        let percent = entry.percent.unwrap_or(0);
        let base = if entry.asleep {
            pal.dim
        } else if entry.low() {
            pal.red
        } else {
            pal.fg
        };
        let pill_pad = if pill { epx(8.0, scale) } else { 0 };
        let mut cx = ox + pill_pad;
        // グリフ。
        let glyph_w = epx(16.0, scale);
        if let Some(face) = icon_face {
            let _ = face;
            let old = SelectObject(dc, glyph_font as _);
            SetTextColor(dc, colorref(base.0, base.1, base.2));
            let mut rect = RECT {
                left: cx,
                top: oy,
                right: cx + glyph_w,
                bottom: oy + row_h,
            };
            let text = wide(&glyph_codepoint(entry.kind).to_string());
            DrawTextW(
                dc,
                text.as_ptr(),
                -1,
                &mut rect,
                DT_CENTER | DT_SINGLELINE | DT_VCENTER,
            );
            SelectObject(dc, old);
        } else {
            draw_glyph_small(
                dc,
                entry.kind,
                colorref(base.0, base.1, base.2),
                cx,
                oy,
                glyph_w,
                row_h,
            );
        }
        cx += glyph_w + epx(4.0, scale);
        // 残量数字 (等幅セルに 1 桁ずつ)。
        let old = SelectObject(dc, num_font as _);
        SetTextColor(dc, colorref(base.0, base.1, base.2));
        let cell = digit_cell(dc);
        for ch in percent.to_string().chars() {
            let mut rect = RECT {
                left: cx,
                top: oy,
                right: cx + cell,
                bottom: oy + row_h,
            };
            let text = wide(&ch.to_string());
            DrawTextW(
                dc,
                text.as_ptr(),
                -1,
                &mut rect,
                DT_CENTER | DT_SINGLELINE | DT_VCENTER,
            );
            cx += cell;
        }
        let pct_w = text_width(dc, "%");
        let mut rect = RECT {
            left: cx,
            top: oy,
            right: cx + pct_w,
            bottom: oy + row_h,
        };
        let text = wide("%");
        DrawTextW(
            dc,
            text.as_ptr(),
            -1,
            &mut rect,
            DT_CENTER | DT_SINGLELINE | DT_VCENTER,
        );
        cx += pct_w;
        SelectObject(dc, old);
        // 充電マーク。
        if let Some(mark) = charge_mark(entry) {
            cx += epx(2.0, scale);
            let bolt_w = epx(12.0, scale);
            if icon_face.is_some() {
                let old = SelectObject(dc, bolt_font as _);
                SetTextColor(dc, colorref(pal.green.0, pal.green.1, pal.green.2));
                let mut rect = RECT {
                    left: cx,
                    top: oy,
                    right: cx + bolt_w,
                    bottom: oy + row_h,
                };
                let text = wide(&mark.to_string());
                DrawTextW(
                    dc,
                    text.as_ptr(),
                    -1,
                    &mut rect,
                    DT_CENTER | DT_SINGLELINE | DT_VCENTER,
                );
                SelectObject(dc, old);
            } else {
                // フォントなし: 稲妻 / チェックを線画する。
                let pen = CreatePen(PS_SOLID, 2, colorref(pal.green.0, pal.green.1, pal.green.2));
                let old_pen = SelectObject(dc, pen as _);
                let cy = oy + row_h / 2;
                if entry.percent.is_some_and(|p| p >= 100) {
                    MoveToEx(dc, cx + 1, cy, std::ptr::null_mut());
                    LineTo(dc, cx + bolt_w / 2, cy + epx(4.0, scale));
                    LineTo(dc, cx + bolt_w - 1, cy - epx(4.0, scale));
                } else {
                    MoveToEx(
                        dc,
                        cx + bolt_w * 2 / 3,
                        cy - epx(6.0, scale),
                        std::ptr::null_mut(),
                    );
                    LineTo(dc, cx + bolt_w / 4, cy + epx(1.0, scale));
                    LineTo(dc, cx + bolt_w / 2, cy + epx(1.0, scale));
                    LineTo(dc, cx + bolt_w / 3, cy + epx(6.0, scale));
                }
                SelectObject(dc, old_pen);
                DeleteObject(pen as _);
            }
            cx += bolt_w;
        }
        // ロックキー状態 (ON のものだけ緑で表示)。
        let lock_text = super::lock_label(entry.locks);
        if !lock_text.is_empty() {
            cx += epx(6.0, scale);
            let old = SelectObject(dc, num_font as _);
            SetTextColor(dc, colorref(pal.green.0, pal.green.1, pal.green.2));
            let lw = text_width(dc, &lock_text);
            let mut rect = RECT {
                left: cx,
                top: oy,
                right: cx + lw,
                bottom: oy + row_h,
            };
            let text = wide(&lock_text);
            DrawTextW(
                dc,
                text.as_ptr(),
                -1,
                &mut rect,
                DT_CENTER | DT_SINGLELINE | DT_VCENTER,
            );
            SelectObject(dc, old);
        }
    }

    /// アイコンフォントが無い環境向けの簡易グリフ線画。
    unsafe fn draw_glyph_small(
        dc: HDC,
        kind: IconKind,
        color: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) {
        let pen = CreatePen(PS_SOLID, 1, color);
        let old_pen = SelectObject(dc, pen as _);
        let brush = CreateSolidBrush(color);
        let old_brush = SelectObject(dc, brush as _);
        let cy = y + h / 2;
        match kind {
            IconKind::Keyboard => {
                Rectangle(dc, x, cy - w / 4, x + w, cy + w / 4);
                for row in 0..2 {
                    for col in 0..4 {
                        let px = x + 2 + col * (w / 4);
                        let py = cy - w / 8 + row * (w / 4);
                        Ellipse(dc, px, py, px + 2, py + 2);
                    }
                }
            }
            IconKind::Mouse => {
                RoundRect(
                    dc,
                    x + w / 4,
                    cy - w / 2,
                    x + w * 3 / 4,
                    cy + w / 2,
                    w / 2,
                    w / 2,
                );
                MoveToEx(dc, x + w / 2, cy - w / 2, std::ptr::null_mut());
                LineTo(dc, x + w / 2, cy - w / 6);
            }
            IconKind::Controller => {
                RoundRect(dc, x, cy - w / 4, x + w, cy + w / 4, w / 3, w / 3);
                MoveToEx(dc, x + w / 4, cy - w / 8, std::ptr::null_mut());
                LineTo(dc, x + w / 4, cy + w / 8);
                MoveToEx(dc, x + w / 8, cy, std::ptr::null_mut());
                LineTo(dc, x + w * 3 / 8, cy);
                Ellipse(
                    dc,
                    x + w * 5 / 8,
                    cy - w / 8,
                    x + w * 5 / 8 + 3,
                    cy - w / 8 + 3,
                );
                Ellipse(dc, x + w * 3 / 4, cy, x + w * 3 / 4 + 3, cy + 3);
            }
            IconKind::Other => {
                Rectangle(dc, x, cy - w / 4, x + w - 3, cy + w / 4);
                Rectangle(dc, x + w - 3, cy - w / 8, x + w, cy + w / 8);
            }
        }
        SelectObject(dc, old_brush);
        DeleteObject(brush as _);
        SelectObject(dc, old_pen);
        DeleteObject(pen as _);
    }

    /// ストリップを描画して UpdateLayeredWindow で反映する。
    unsafe fn render_strip(
        hwnd: HWND,
        layout: &StripLayout,
        light: bool,
        pill: bool,
        hover: bool,
    ) -> bool {
        use windows_sys::Win32::Foundation::SIZE;
        use windows_sys::Win32::Graphics::Gdi::{
            AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION, FW_NORMAL,
        };
        use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
        use windows_sys::Win32::UI::WindowsAndMessaging::{UpdateLayeredWindow, ULW_ALPHA};
        let (w, h) = (layout.width, layout.height);
        if w <= 0 || h <= 0 {
            return false;
        }
        // DPI はタスクバー基準 (レイアウト計算と揃える)。
        let tray_class = wide("Shell_TrayWnd");
        let tray = windows_sys::Win32::UI::WindowsAndMessaging::FindWindowW(
            tray_class.as_ptr(),
            std::ptr::null(),
        );
        let dpi = if tray.is_null() {
            96
        } else {
            GetDpiForWindow(tray)
        };
        let scale = if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 };
        let pal = palette(light);
        let icon_face = icon_font();

        let screen_dc = GetDC(std::ptr::null_mut());
        if screen_dc.is_null() {
            return false;
        }
        let dc = CreateCompatibleDC(screen_dc);
        ReleaseDC(std::ptr::null_mut(), screen_dc);
        if dc.is_null() {
            return false;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let bitmap: HBITMAP =
            CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if bitmap.is_null() || bits.is_null() {
            DeleteDC(dc);
            return false;
        }
        let old_bitmap = SelectObject(dc, bitmap as _);
        let glyph_font = make_font(
            icon_face.as_deref().unwrap_or("Segoe UI"),
            epx(16.0, scale),
            FW_NORMAL as i32,
        );
        let num_font = make_font(&text_font(), epx(12.0, scale), FW_BOLD as i32);
        let bolt_font = make_font(
            icon_face.as_deref().unwrap_or("Segoe UI"),
            epx(12.0, scale),
            FW_NORMAL as i32,
        );
        SetBkMode(dc, TRANSPARENT as i32);

        let row_h = if layout.vertical { epx(28.0, scale) } else { h };
        let draw_scene = |dc: HDC| {
            for (item, ox, oy) in &layout.placed {
                // 縦並びではアイテムを中央寄せする。
                let ox = if layout.vertical {
                    (w - item.width) / 2
                } else {
                    *ox
                };
                draw_strip_item(
                    dc, item, ox, *oy, row_h, scale, &pal, pill, &icon_face, glyph_font, num_font,
                    bolt_font,
                );
            }
            if layout.overflow > 0 {
                let old = SelectObject(dc, num_font as _);
                SetTextColor(dc, colorref(pal.fg.0, pal.fg.1, pal.fg.2));
                let (ox, oy) = layout.overflow_pos;
                let mut rect = RECT {
                    left: ox,
                    top: oy,
                    right: ox + layout.overflow_w,
                    bottom: oy + row_h,
                };
                let text = wide(&format!("+{}", layout.overflow));
                DrawTextW(
                    dc,
                    text.as_ptr(),
                    -1,
                    &mut rect,
                    DT_CENTER | DT_SINGLELINE | DT_VCENTER,
                );
                SelectObject(dc, old);
            }
        };

        // 1 パス目: 黒背景。2 パス目: 白背景。差分からアルファを復元する。
        let full = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        let black = CreateSolidBrush(0);
        FillRect(dc, &full, black);
        DeleteObject(black as _);
        draw_scene(dc);
        let pixels = std::slice::from_raw_parts(bits as *const u32, (w * h) as usize);
        let black_pass: Vec<u32> = pixels.to_vec();
        let white = CreateSolidBrush(0x00FF_FFFF);
        FillRect(dc, &full, white);
        DeleteObject(white as _);
        draw_scene(dc);

        // 半透明シェイプ (ピル / ホバー) のマスク。
        let mut shapes: Vec<(RECT, f32, (u8, u8, u8), u8)> = Vec::new();
        if pill {
            for (item, ox, oy) in &layout.placed {
                let ox = if layout.vertical {
                    (w - item.width) / 2
                } else {
                    *ox
                };
                let rect = RECT {
                    left: ox,
                    top: oy + epx(2.0, scale),
                    right: ox + item.width,
                    bottom: oy + row_h - epx(2.0, scale),
                };
                shapes.push((rect, (row_h as f32) / 2.0, pal.pill.0, pal.pill.1));
            }
        }
        if hover {
            let inset = epx(2.0, scale);
            shapes.push((
                RECT {
                    left: inset,
                    top: inset,
                    right: w - inset,
                    bottom: h - inset,
                },
                epx(4.0, scale) as f32,
                pal.hover.0,
                pal.hover.1,
            ));
        }

        let pixels = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);
        for y in 0..h {
            for x in 0..w {
                let idx = (y * w + x) as usize;
                let b = black_pass[idx];
                let wp = pixels[idx];
                let diff = ((wp & 0xFF) as i32 - (b & 0xFF) as i32)
                    + (((wp >> 8) & 0xFF) as i32 - ((b >> 8) & 0xFF) as i32)
                    + (((wp >> 16) & 0xFF) as i32 - ((b >> 16) & 0xFF) as i32);
                let mut alpha = (255 - diff / 3).clamp(0, 255) as u32;
                if alpha < 8 {
                    alpha = 0;
                }
                // 黒背景パスの RGB はそのまま乗算済みアルファ色。
                let mut rgb = b & 0x00FF_FFFF;
                if alpha == 0 {
                    rgb = 0;
                    for (rect, radius, color, shape_alpha) in &shapes {
                        if in_rounded_rect(x, y, rect, *radius) && (*shape_alpha as u32) > alpha {
                            alpha = *shape_alpha as u32;
                            let a = alpha;
                            rgb = ((color.0 as u32 * a / 255)
                                | ((color.1 as u32 * a / 255) << 8)
                                | ((color.2 as u32 * a / 255) << 16))
                                & 0x00FF_FFFF;
                        }
                    }
                }
                if alpha == 0 {
                    // 全面でマウスを受けるため最小アルファ 1 (ほぼ不可視)。
                    alpha = 1;
                    rgb = 0;
                }
                pixels[idx] = (alpha << 24) | rgb;
            }
        }

        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let dst = POINT {
            x: layout.x,
            y: layout.y,
        };
        let size = SIZE { cx: w, cy: h };
        let src = POINT { x: 0, y: 0 };
        let ok = UpdateLayeredWindow(
            hwnd,
            std::ptr::null_mut(),
            &dst,
            &size,
            dc,
            &src,
            0,
            &blend,
            ULW_ALPHA,
        ) != 0;

        DeleteObject(glyph_font as _);
        DeleteObject(num_font as _);
        DeleteObject(bolt_font as _);
        SelectObject(dc, old_bitmap);
        DeleteObject(bitmap as _);
        DeleteDC(dc);
        ok
    }

    /// ストリップウィンドウを作る (初回のみ)。
    unsafe fn ensure_strip_window() -> HWND {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
            WS_POPUP,
        };
        let existing = STRIP_HWND.load(Ordering::SeqCst) as HWND;
        if !existing.is_null() {
            return existing;
        }
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name = wide("DeviceHubStripWindow");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(strip_wndproc),
            hInstance: hinstance,
            lpszClassName: class_name.as_ptr(),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            class_name.as_ptr(),
            std::ptr::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );
        if !hwnd.is_null() {
            STRIP_HWND.store(hwnd as isize, Ordering::SeqCst);
            ensure_tooltip(hwnd);
        }
        hwnd
    }

    #[repr(C)]
    struct ToolInfoW {
        cb_size: u32,
        flags: u32,
        hwnd: HWND,
        id: usize,
        rect: RECT,
        hinst: isize,
        text: *mut u16,
        lparam: LPARAM,
        reserved: *mut std::ffi::c_void,
    }

    /// ストリップ用ツールチップを作る (初回のみ)。
    unsafe fn ensure_tooltip(strip: HWND) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, SendMessageW, WS_EX_TOPMOST, WS_POPUP,
        };
        if TOOLTIP_HWND.load(Ordering::SeqCst) != 0 {
            return;
        }
        let class_name = wide("tooltips_class32");
        let hinstance = GetModuleHandleW(std::ptr::null());
        // TTS_ALWAYSTIP | TTS_NOPREFIX
        let tip = CreateWindowExW(
            WS_EX_TOPMOST,
            class_name.as_ptr(),
            std::ptr::null(),
            WS_POPUP | 0x01 | 0x02,
            0,
            0,
            0,
            0,
            strip,
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );
        if tip.is_null() {
            return;
        }
        TOOLTIP_HWND.store(tip as isize, Ordering::SeqCst);
        // TTM_SETMAXTIPWIDTH (WM_USER + 24): 複数行表示を有効にする。
        SendMessageW(tip, WM_USER + 24, 0, 360);
        let mut info = ToolInfoW {
            cb_size: std::mem::size_of::<ToolInfoW>() as u32,
            // TTF_IDISHWND | TTF_SUBCLASS
            flags: 0x0001 | 0x0010,
            hwnd: strip,
            id: strip as usize,
            rect: RECT::default(),
            hinst: 0,
            text: std::ptr::null_mut(),
            lparam: 0,
            reserved: std::ptr::null_mut(),
        };
        // TTM_ADDTOOLW (WM_USER + 50)
        SendMessageW(tip, WM_USER + 50, 0, &mut info as *mut ToolInfoW as LPARAM);
    }

    /// ツールチップの文面を更新する。
    unsafe fn update_tooltip(strip: HWND, text: &str) {
        use windows_sys::Win32::UI::WindowsAndMessaging::SendMessageW;
        let tip = TOOLTIP_HWND.load(Ordering::SeqCst) as HWND;
        if tip.is_null() {
            return;
        }
        let wide_text = wide(text);
        let ptr = {
            let mut stored = TOOLTIP_TEXT.lock().unwrap();
            *stored = wide_text;
            stored.as_mut_ptr()
        };
        let mut info = ToolInfoW {
            cb_size: std::mem::size_of::<ToolInfoW>() as u32,
            flags: 0x0001 | 0x0010,
            hwnd: strip,
            id: strip as usize,
            rect: RECT::default(),
            hinst: 0,
            text: ptr,
            lparam: 0,
            reserved: std::ptr::null_mut(),
        };
        // TTM_UPDATETIPTEXTW (WM_USER + 57)
        SendMessageW(tip, WM_USER + 57, 0, &mut info as *mut ToolInfoW as LPARAM);
    }

    fn strip_signature(
        entries: &[BatteryEntry],
        pill: bool,
        light: bool,
        hover: bool,
        layout: &StripLayout,
    ) -> u64 {
        // FNV-1a で表示内容の指紋を作る (無変化時の再描画回避)。
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |v: u64| {
            hash ^= v;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        };
        mix(pill as u64);
        mix(light as u64);
        mix(hover as u64);
        mix(layout.x as i64 as u64);
        mix(layout.y as i64 as u64);
        mix(layout.width as u64);
        mix(layout.height as u64);
        mix(layout.overflow as u64);
        for e in entries {
            for b in e.key.bytes() {
                mix(b as u64);
            }
            mix(e.percent.unwrap_or(255) as u64);
            mix(e.charging as u64);
            mix(e.asleep as u64);
            mix(e.kind as u64);
            mix(e.locks.map(|l| l.bits()).unwrap_or(255) as u64);
        }
        hash
    }

    /// ストリップ表示を現在の状態に合わせる (トレイスレッドから呼ぶ)。
    unsafe fn update_strip() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IsWindowVisible, SetWindowPos, ShowWindow, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE, SW_HIDE, SW_SHOWNOACTIVATE,
        };
        let (mode, pill) = display_mode();
        let entries: Vec<BatteryEntry> = BATTERY
            .lock()
            .map(|b| b.iter().filter(|e| e.wants_icon()).cloned().collect())
            .unwrap_or_default();
        let strip = STRIP_HWND.load(Ordering::SeqCst) as HWND;
        if mode != DisplayMode::Strip || entries.is_empty() {
            if !strip.is_null() && IsWindowVisible(strip) != 0 {
                ShowWindow(strip, SW_HIDE);
            }
            if let Ok(mut sig) = STRIP_SIG.lock() {
                *sig = 0;
            }
            return;
        }
        let Some(layout) = strip_layout(&entries, pill) else {
            if !strip.is_null() && IsWindowVisible(strip) != 0 {
                ShowWindow(strip, SW_HIDE);
            }
            if let Ok(mut sig) = STRIP_SIG.lock() {
                *sig = 0;
            }
            return;
        };
        let hwnd = ensure_strip_window();
        if hwnd.is_null() {
            return;
        }
        let light = system_light_theme();
        let hover = STRIP_HOVER.load(Ordering::SeqCst);
        let sig = strip_signature(&entries, pill, light, hover, &layout);
        let changed = STRIP_SIG.lock().map(|s| *s != sig).unwrap_or(true);
        if changed {
            if render_strip(hwnd, &layout, light, pill, hover) {
                if let Ok(mut s) = STRIP_SIG.lock() {
                    *s = sig;
                }
                let all: Vec<BatteryEntry> = BATTERY.lock().map(|b| b.clone()).unwrap_or_default();
                update_tooltip(hwnd, &tip_text(&all));
            }
        }
        if IsWindowVisible(hwnd) == 0 {
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        // タスクバーより前面を保つ (位置・サイズは ULW 側で設定済み)。
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
        );
    }

    /// 個別アイコンを全部消す (ストリップ / なし表示への切替時)。
    unsafe fn clear_device_icons(hwnd: HWND) {
        if let Ok(mut icons) = ICONS.lock() {
            for (_, icon) in icons.drain() {
                delete_notify_icon(hwnd, icon.uid);
                DestroyIcon(icon.hicon as HICON);
            }
        }
    }

    unsafe extern "system" fn strip_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
            TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
        };
        match msg {
            WM_MOUSEMOVE_MSG => {
                if !STRIP_HOVER.swap(true, Ordering::SeqCst) {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    TrackMouseEvent(&mut tme);
                    request_refresh();
                }
                0
            }
            WM_MOUSELEAVE_MSG => {
                if STRIP_HOVER.swap(false, Ordering::SeqCst) {
                    request_refresh();
                }
                0
            }
            WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                send_event(TrayEvent::Show);
                0
            }
            WM_RBUTTONUP | WM_CONTEXTMENU => {
                show_menu(hwnd);
                0
            }
            WM_DESTROY => 0,
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    /// メッセージウィンドウへ再描画を依頼する。
    fn request_refresh() {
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
}
