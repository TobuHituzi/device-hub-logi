//! divert (転送) されたキー押下の実行。
//!
//! HID++ のキーボード特殊キーは、割り当てを変えると押下がデバイスから
//! ホストへ通知 (divertedButtonsEvent) として届き、割り当て先の動作は
//! ホスト側が実行する方式 (Logi Options+ と同じ)。ドライバが溜めた
//! `DivertEvent` を store のワーカーがここへ渡し、Windows の SendInput
//! で割り当て先相当のキー/ボタンを送る。
//!
//! 対応する割り当て先は、キーとして送れるものに限る (メディア/音量/
//! 検索/電卓/メニュー/キャプチャ、Win+D・Win+Tab・Alt+Tab の組合せ、
//! 画面ロック、マウスボタン、マウスボタンへのキー割り当て = 疑似タスク
//! ID `0x8000 | VK`)。接続先切替や Fn 切替のようなデバイス側
//! 動作は対象外で、押しても何もしない。

use devhub_core::model::{DeviceState, SettingValue};
use std::collections::HashMap;

/// 状態スナップショットから divert 対象表 (割り当て元 CID → 割り当て先
/// CID) を作る。`reprog_*` 設定で「既定」(0) 以外が選ばれているもの。
/// 「無効」(-1) は割り当て先 0 (実行側で何もしない番兵) として入れる
/// — イベント自体は拾わないと、キーを離した判定が残るため。
pub fn map_from_state(st: &DeviceState) -> HashMap<u16, u16> {
    let mut out = HashMap::new();
    for (id, v) in &st.settings {
        if let Some(hex) = id.strip_prefix("reprog_") {
            if let (Ok(cid), SettingValue::Choice(choice)) =
                (u16::from_str_radix(hex, 16), v)
            {
                if *choice == -1 {
                    out.insert(cid, 0);
                } else if *choice != 0 {
                    out.insert(cid, *choice as u16);
                }
            }
        }
    }
    out
}

#[cfg(not(windows))]
pub fn execute_task(_tid: u16, _pressed: bool) {}

#[cfg(windows)]
pub fn execute_task(tid: u16, pressed: bool) {
    imp::execute(tid, pressed);
}

#[cfg(windows)]
mod imp {
    use windows::Win32::System::Shutdown::LockWorkStation;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MOUSEINPUT, MOUSE_EVENT_FLAGS,
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP,
        VIRTUAL_KEY,
    };

    /// 割り当て先 1 件分の実行方法。
    enum Act {
        /// 単キー (VK コード、拡張キーか)。
        Vk(u16, bool),
        /// 組合せキー (修飾→本体の順に押し、逆順に離す)。
        Combo(&'static [u16]),
        /// 画面ロック (押した瞬間だけ)。
        Lock,
        /// マウスボタン (down/up フラグと X ボタンのデータ)。
        Mouse {
            down: MOUSE_EVENT_FLAGS,
            up: MOUSE_EVENT_FLAGS,
            data: u32,
        },
    }

    fn action_for(tid: u16) -> Option<Act> {
        // マウスボタンへのキー割り当て (疑似タスク ID: 0x8000 | VK コード)。
        // 矢印・編集キー系と右修飾・Win・Num Lock は拡張キーとして送る。
        if (0x8000..0x8100).contains(&tid) {
            let vk = tid & 0x00FF;
            let ext = matches!(
                vk,
                0x21 | 0x22
                    | 0x23
                    | 0x24
                    | 0x25
                    | 0x26
                    | 0x27
                    | 0x28
                    | 0x2D
                    | 0x2E
                    | 0x5B
                    | 0x5C
                    | 0x90
                    | 0xA3
                    | 0xA5
            );
            return Some(Act::Vk(vk, ext));
        }
        Some(match tid {
            // メディア・音量 (拡張キーとして送る)。
            0x00E4 => Act::Vk(0xB1, true),  // 前の曲: MEDIA_PREV_TRACK
            0x00E5 => Act::Vk(0xB3, true),  // 再生/一時停止: MEDIA_PLAY_PAUSE
            0x00E6 => Act::Vk(0xB0, true),  // 次の曲: MEDIA_NEXT_TRACK
            0x00E7 => Act::Vk(0xAD, true),  // ミュート: VOLUME_MUTE
            0x00E8 => Act::Vk(0xAE, true),  // 音量－: VOLUME_DOWN
            0x00E9 => Act::Vk(0xAF, true),  // 音量＋: VOLUME_UP
            0x000A => Act::Vk(0xB7, true),  // 電卓: LAUNCH_APP2
            0x00D4 => Act::Vk(0xAA, true),  // 検索: BROWSER_SEARCH
            0x00EA => Act::Vk(0x5D, false), // メニュー: APPS
            0x00BF => Act::Vk(0x2C, false), // 画面キャプチャ: SNAPSHOT
            // 組合せキー。
            0x006E => Act::Combo(&[0x5B, 0x44]), // デスクトップ表示: Win+D
            0x00E0 => Act::Combo(&[0x5B, 0x09]), // タスクビュー: Win+Tab
            0x0100 => Act::Combo(&[0x12, 0x09]), // アプリ切替: Alt+Tab
            // 画面ロック (Win+L は SendInput では送れないため API で)。
            0x006F => Act::Lock,
            // マウスボタン。
            0x0050 => Act::Mouse { down: MOUSEEVENTF_LEFTDOWN, up: MOUSEEVENTF_LEFTUP, data: 0 },
            0x0051 => Act::Mouse { down: MOUSEEVENTF_RIGHTDOWN, up: MOUSEEVENTF_RIGHTUP, data: 0 },
            0x0052 => Act::Mouse { down: MOUSEEVENTF_MIDDLEDOWN, up: MOUSEEVENTF_MIDDLEUP, data: 0 },
            0x0053 => Act::Mouse { down: MOUSEEVENTF_XDOWN, up: MOUSEEVENTF_XUP, data: 1 },
            0x0056 => Act::Mouse { down: MOUSEEVENTF_XDOWN, up: MOUSEEVENTF_XUP, data: 2 },
            _ => return None,
        })
    }

    fn key_input(vk: u16, extended: bool, up: bool) -> INPUT {
        let mut flags = KEYBD_EVENT_FLAGS(0);
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if up {
            flags |= KEYEVENTF_KEYUP;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: 0,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn mouse_input(flags: MOUSE_EVENT_FLAGS, data: u32) -> INPUT {
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn send(inputs: &[INPUT]) {
        if inputs.is_empty() {
            return;
        }
        unsafe {
            SendInput(inputs, std::mem::size_of::<INPUT>() as i32);
        }
    }

    pub fn execute(tid: u16, pressed: bool) {
        let Some(act) = action_for(tid) else {
            return;
        };
        match act {
            Act::Vk(vk, ext) => send(&[key_input(vk, ext, !pressed)]),
            Act::Combo(keys) => {
                if pressed {
                    let inputs: Vec<INPUT> =
                        keys.iter().map(|&vk| key_input(vk, false, false)).collect();
                    send(&inputs);
                } else {
                    let inputs: Vec<INPUT> =
                        keys.iter().rev().map(|&vk| key_input(vk, false, true)).collect();
                    send(&inputs);
                }
            }
            Act::Lock => {
                if pressed {
                    unsafe {
                        let _ = LockWorkStation();
                    }
                }
            }
            Act::Mouse { down, up, data } => {
                send(&[mouse_input(if pressed { down } else { up }, data)]);
            }
        }
    }
}
