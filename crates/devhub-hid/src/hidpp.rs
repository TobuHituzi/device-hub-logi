//! Logitech HID++ 2.0 ドライバ (Unifying / Bolt レシーバー経由)。
//!
//! ワイヤ形式 (HID++ 2.0 仕様ドラフトと公開されている実装知見に基づく。新規実装であり
//! Solaar (GPL) のコードは移植していない):
//!
//! - 要求は long レポート `0x11` (20B):
//!   `[0x11][device][feature_idx][function<<4 | sw_id][params 16B]`
//!   device はレシーバー配下のスロット番号 (1..=6)。直結デバイスは 0。
//! - 応答の照合は `[feature_idx][function<<4|sw_id]` が要求と一致すること。
//!   一致しないフレーム (通知 = sw_id 0 の自発フレーム、他スロット宛て) は読み捨てる。
//! - エラー応答は 2 形式:
//!   short: `[0x10][device][0x8F][feature_idx][func][err]`
//!   long:  `[0x11][device][0xFF][feature_idx][func][err]`
//! - 対応機能は機種名ではなくフィーチャー ID の有無で判定する (ROOT `0x0000` →
//!   FEATURE_SET `0x0001` で一覧を引く)。デバイスが応答しない = スリープ中として扱う。
//!
//! Windows ではレシーバーの HID++ コレクションが分かれている (実機確認 2026-11-19):
//! Col01 (usage 0x0001) は short レポート `0x10` 専用で long の送信は OS が拒否し、
//! long レポート `0x11` は Col02 (usage 0x0002) で送る。registry の usage は 0x0002。
//!
//! 対応する設定 (汎用 `SettingSpec` で宣言し、UI は自動で出る):
//! - Fn 切替: `0x40A3` (K375S FN INVERSION) / `0x40A0` (FN INVERSION)
//! - ポインタ速度: `0x2205` (POINTER_SPEED、倍率は 256 倍の固定小数点)
//! - 電池: `0x1000` (BATTERY_STATUS)
//!
//! ボタン/キーの割り当て変更 (`0x1B04` REPROG CONTROLS V4) も実装済み。
//!
//! 起床の即時復元: `0x1D4B` (WIRELESS_DEVICE_STATUS) の function 0 通知と、
//! レシーバーの `0x41` (wireless link established、short レポート) を
//! 通知リスナーで拾い、開き直し・全読み直しを待たずに保存済みの
//! ポインタ速度と Fロック固定を直接書き戻す。全読み直しは
//! `HubEvent::Woke` 経由で後段に非同期で行い、2 秒ポーリングと
//! PC 復帰イベントは通知が届かない場合の保険として残す。

use devhub_core::backend::*;
use devhub_core::model::*;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::transport::Channel;

// ------------------------------------------------------------------ フィーチャー ID

pub const F_ROOT: u16 = 0x0000;
pub const F_FEATURE_SET: u16 = 0x0001;
pub const F_DEVICE_FW_VERSION: u16 = 0x0003;
pub const F_DEVICE_NAME: u16 = 0x0005;
pub const F_BATTERY_STATUS: u16 = 0x1000;
pub const F_REPROG_CONTROLS_V4: u16 = 0x1B04;
pub const F_WIRELESS_DEVICE_STATUS: u16 = 0x1D4B;
pub const F_POINTER_SPEED: u16 = 0x2205;
pub const F_FN_INVERSION: u16 = 0x40A0;
pub const F_K375S_FN_INVERSION: u16 = 0x40A3;

/// 自前アプリの software ID。0 は通知用に予約。Options+ 等と応答を取り合わない値にする。
const SW_ID: u8 = 0x07;
/// 1 回の要求で読み捨てるフレーム数の上限 (通知が混ざるため)。
const MAX_FRAMES: usize = 16;
/// 応答待ち (1 フレーム分)。
const RECV_TIMEOUT_MS: i32 = 400;

// ------------------------------------------------------------------ セッション

/// 1 デバイス (スロット) との HID++ 会話。フィーチャー表は初回に引いてキャッシュする。
pub struct Session {
    ch: Arc<Channel>,
    pub slot: u8,
    features: Mutex<Option<BTreeMap<u16, u8>>>,
    /// 要求 1 往復の占有ロック (request が保持する)。
    req_lock: Mutex<()>,
}

impl Session {
    pub fn new(ch: Arc<Channel>, slot: u8) -> Self {
        Self {
            ch,
            slot,
            features: Mutex::new(None),
            req_lock: Mutex::new(()),
        }
    }

    /// HID++ 要求 1 往復。返り値は応答の params 部分。
    pub fn request(&self, feature_idx: u8, function: u8, params: &[u8]) -> HubResult<Vec<u8>> {
        // 1 往復の間は占有する。送信と受信の間に別の要求が割り込むと、
        // 互いの応答を読み捨て合って両方ともタイムアウトしてしまう
        // (Fロック固定の監視スレッドが同じセッションを共有するため)。
        let _guard = self.req_lock.lock().unwrap_or_else(|p| p.into_inner());
        let func_byte = (function << 4) | SW_ID;
        // [device][feature][func][params 16B] = 19B。先頭に report ID が付いて 20B。
        let mut body = vec![self.slot, feature_idx, func_byte];
        body.extend_from_slice(params);
        body.resize(19, 0);
        // 送信は通常の write (WriteFile)。long レポートは usage 0x0002 の
        // コレクション (Col02) でしか送れないため、registry はそちらに合わせる。
        // Col01 (usage 0x0001) は short レポート専用で、long は OS に拒否される。
        self.ch.send_report(0x11, &body)?;
        for _ in 0..MAX_FRAMES {
            let frame = match self.ch.recv(RECV_TIMEOUT_MS) {
                Ok(f) => f,
                Err(HubError::Protocol(e)) if e.contains("timeout") || e.contains("no reply") => {
                    // 応答が無い = スリープ中/不在。
                    return Err(HubError::Disconnected);
                }
                Err(e) => return Err(e),
            };
            if frame.len() < 4 || frame[1] != self.slot {
                continue;
            }
            let data = &frame[2..];
            // エラー応答 (0x8F は short 形式、0xFF は long 形式)。err は data[3]。
            if data[0] == 0x8F || data[0] == 0xFF {
                if data.len() >= 4 && data[1] == feature_idx && data[2] == func_byte {
                    return Err(HubError::Protocol(format!(
                        "HID++ エラー (feature {feature_idx}, function {function}): code {}",
                        data[3]
                    )));
                }
                continue;
            }
            if data[0] == feature_idx && data[1] == func_byte {
                return Ok(data[2..].to_vec());
            }
            // 通知などは読み捨てて次のフレームへ。
        }
        Err(HubError::Disconnected)
    }

    /// フィーチャー ID → インデックス表。初回だけ実機に聞く。
    pub fn feature_map(&self) -> HubResult<BTreeMap<u16, u8>> {
        if let Some(m) = self
            .features
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            return Ok(m);
        }
        // ROOT (index 0 固定) の getFeature で FEATURE_SET のインデックスを得る。
        let r = self.request(0, 0, &F_FEATURE_SET.to_be_bytes())?;
        let fs_idx = *r.first().ok_or_else(|| HubError::Protocol("FEATURE_SET 応答が空".into()))?;
        if fs_idx == 0 {
            return Err(HubError::Protocol("FEATURE_SET が無い (HID++ 2.0 非対応?)".into()));
        }
        let count = self.request(fs_idx, 0, &[])?.first().copied().unwrap_or(0);
        let mut map = BTreeMap::new();
        map.insert(F_ROOT, 0);
        map.insert(F_FEATURE_SET, fs_idx);
        for i in 0..count.min(64) {
            let Ok(r) = self.request(fs_idx, 1, &[i]) else {
                continue;
            };
            if r.len() >= 2 {
                let id = u16::from_be_bytes([r[0], r[1]]);
                if id != 0 {
                    map.insert(id, i);
                }
            }
        }
        *self.features.lock().unwrap_or_else(|p| p.into_inner()) = Some(map.clone());
        Ok(map)
    }

    pub fn has(&self, feature: u16) -> bool {
        self.feature_map()
            .map(|m| m.contains_key(&feature))
            .unwrap_or(false)
    }

    fn idx(&self, feature: u16) -> HubResult<u8> {
        self.feature_map()?
            .get(&feature)
            .copied()
            .ok_or(HubError::Unsupported("HID++ フィーチャー"))
    }

    /// フィーチャー ID 指定の要求。
    pub fn call(&self, feature: u16, function: u8, params: &[u8]) -> HubResult<Vec<u8>> {
        let idx = self.idx(feature)?;
        self.request(idx, function, params)
    }

    /// フィーチャー ID 指定の要求 (書き込み系用)。無応答 (Disconnected) の
    /// ときだけ最大 3 回まで送り直す。レシーバーの混雑や通知の割り込みで
    /// 応答を 1 回取りこぼしても書き込みが即失敗しないようにするため。
    /// プロトコルエラー等の恒常的な失敗はそのまま返す。
    pub fn call_retry(&self, feature: u16, function: u8, params: &[u8]) -> HubResult<Vec<u8>> {
        let idx = self.idx(feature)?;
        let mut attempt = 0;
        loop {
            match self.request(idx, function, params) {
                Err(HubError::Disconnected) if attempt < 2 => {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(60));
                }
                other => return other,
            }
        }
    }

    // ---------------------------------------------------------- 個別フィーチャー

    /// DEVICE_NAME: (表示名, 種別)。名前は 16B ずつ分割して届く。
    pub fn device_name_kind(&self) -> HubResult<(String, DeviceKind)> {
        let total = self.call(F_DEVICE_NAME, 0, &[])?.first().copied().unwrap_or(0) as usize;
        let mut name = Vec::new();
        let mut offset = 0usize;
        while offset < total && offset < 128 {
            let chunk = self.call(F_DEVICE_NAME, 1, &[offset as u8])?;
            if chunk.is_empty() {
                break;
            }
            let take = chunk.len().min(total - offset);
            name.extend_from_slice(&chunk[..take]);
            offset += take;
        }
        let name = String::from_utf8_lossy(&name).trim().to_string();
        // getDeviceType: 0=Keyboard 1=Mouse 5=Trackball …
        let ty = self.call(F_DEVICE_NAME, 2, &[])?.first().copied().unwrap_or(0xFF);
        let kind = match ty {
            0 => DeviceKind::Keyboard,
            1 | 5 => DeviceKind::Mouse,
            _ => DeviceKind::Other,
        };
        Ok((name, kind))
    }

    /// DEVICE_FW_VERSION: fn0 = エンティティ数、fn1(entity) が
    /// [kind][名前 3B (例 "MPK")][major][minor][build(2B)] を返す
    /// (実機確認 2026-11-19)。kind 0 (メイン) を優先し、表示は "MPK 16.0.16" 形式。
    pub fn firmware(&self) -> HubResult<String> {
        let count = self
            .call(F_DEVICE_FW_VERSION, 0, &[])?
            .first()
            .copied()
            .unwrap_or(0);
        let mut fallback: Option<String> = None;
        for entity in 0..count.min(8) {
            let Ok(r) = self.call(F_DEVICE_FW_VERSION, 1, &[entity]) else {
                continue;
            };
            if r.len() < 8 {
                continue;
            }
            let name = String::from_utf8_lossy(&r[1..4]).trim().to_string();
            let (major, minor) = (r[4], r[5]);
            let build = u16::from_be_bytes([r[6], r[7]]);
            let ver = if build > 0 {
                format!("{major}.{minor}.{build}")
            } else {
                format!("{major}.{minor}")
            };
            let s = if name.is_empty() {
                ver
            } else {
                format!("{name} {ver}")
            };
            if r[0] == 0 {
                return Ok(s);
            }
            if fallback.is_none() {
                fallback = Some(s);
            }
        }
        fallback.ok_or_else(|| HubError::Protocol("FW 情報が取れない".into()))
    }

    /// BATTERY_STATUS: [残量%][次の節目][状態]。状態 1=充電中 3=満充電。
    pub fn battery(&self) -> HubResult<Battery> {
        let r = self.call(F_BATTERY_STATUS, 0, &[])?;
        let percent = r.first().copied().ok_or_else(|| HubError::Protocol("電池応答が空".into()))?;
        let status = r.get(2).copied().unwrap_or(0);
        Ok(Battery {
            percent: Some(percent.min(100)),
            charging: matches!(status, 1 | 3),
        })
    }

    fn fn_feature(&self) -> Option<u16> {
        if self.has(F_K375S_FN_INVERSION) {
            Some(F_K375S_FN_INVERSION)
        } else if self.has(F_FN_INVERSION) {
            Some(F_FN_INVERSION)
        } else {
            None
        }
    }

    /// Fn 切替 (true = F キー優先)。状態は get 応答の param[1]
    /// (実機確認 2026-11-19: Fn+Esc の物理トグルで [00 00 01 01] → [00 01 01 01])。
    pub fn fn_swap(&self) -> HubResult<bool> {
        let f = self.fn_feature().ok_or(HubError::Unsupported("Fn 切替"))?;
        let r = self.call(f, 0, &[])?;
        Ok(r.get(1).copied().unwrap_or(0) != 0)
    }

    /// set は get と同じ構造を丸ごと返す形式 (実機確認 2026-11-19:
    /// 1 バイトだけ送ると先頭バイトに吸われて状態が変わらない)。
    /// 現在の構造を読んで param[1] だけ差し替えて書き戻す。
    pub fn set_fn_swap(&self, on: bool) -> HubResult<()> {
        let f = self.fn_feature().ok_or(HubError::Unsupported("Fn 切替"))?;
        let mut params = self.call_retry(f, 0, &[])?;
        params.resize(4, 0);
        params[1] = on as u8;
        self.call_retry(f, 1, &params)?;
        Ok(())
    }

    /// ポインタ速度の倍率 (1.0 = 等倍)。デバイス内は 256 倍固定小数点。
    pub fn pointer_speed(&self) -> HubResult<f32> {
        let r = self.call(F_POINTER_SPEED, 0, &[])?;
        if r.len() < 2 {
            return Err(HubError::Protocol("ポインタ速度の応答が短い".into()));
        }
        Ok(u16::from_be_bytes([r[0], r[1]]) as f32 / 256.0)
    }

    pub fn set_pointer_speed(&self, mult: f32) -> HubResult<()> {
        let raw = (mult.clamp(0.05, 10.0) * 256.0).round() as u16;
        self.call_retry(F_POINTER_SPEED, 1, &raw.to_be_bytes())?;
        Ok(())
    }

    /// REPROG CONTROLS V4: コントロール一覧 (fn0 = 数、fn1(idx) = 情報)。
    /// 情報は [CID(2B)][TID(2B)][フラグ等] (実機確認 2026-11-19:
    /// K860 は 24 件、MX Ergo は 9 件)。末尾バイトの解釈は報告系 (fn2) の
    /// 形式が確定してから行うため、生のまま保持する。
    pub fn reprog_controls(&self) -> HubResult<Vec<ReprogControl>> {
        let count = self
            .call(F_REPROG_CONTROLS_V4, 0, &[])?
            .first()
            .copied()
            .unwrap_or(0);
        let mut out = Vec::new();
        for i in 0..count.min(64) {
            let r = self.call(F_REPROG_CONTROLS_V4, 1, &[i])?;
            if r.len() < 4 {
                continue;
            }
            out.push(ReprogControl {
                cid: u16::from_be_bytes([r[0], r[1]]),
                tid: u16::from_be_bytes([r[2], r[3]]),
                raw: r[4..].to_vec(),
            });
        }
        Ok(out)
    }

    /// REPROG CONTROLS V4: 現在の割り当て報告 (fn2)。(フラグ, 割り当て先)。
    /// 引数はインデックスではなく CID (実機確認 2026-11-19: インデックス形式は
    /// エラーになる)。応答は [CID(2B)][フラグ][割り当て先(2B)]。
    pub fn control_reporting(&self, cid: u16) -> HubResult<(u8, u16)> {
        // 応答の先頭には対象 CID がエコーされる。要求との照合はフィーチャー
        // 番号と function までしか行わないため、応答が遅れて次の要求に
        // 紛れ込むと、別コントロールの割り当てを読み違えてしまう (復帰
        // 直後に起きやすい)。エコーが合わない応答は捨てて聞き直す。
        for _ in 0..3 {
            let r = self.call(F_REPROG_CONTROLS_V4, 2, &cid.to_be_bytes())?;
            if r.len() < 5 {
                return Err(HubError::Protocol("割り当て報告の応答が短い".into()));
            }
            if u16::from_be_bytes([r[0], r[1]]) == cid {
                return Ok((r[2], u16::from_be_bytes([r[3], r[4]])));
            }
        }
        Err(HubError::Protocol(
            "割り当て報告の CID が一致しない".into(),
        ))
    }

    /// fn3 書き込みの前に現在のフラグを読む (タスクだけを差し替えるため)。
    /// 読み取りと同じく、CID エコーが合わない応答は読み直す。
    fn current_flags(&self, cid: u16) -> HubResult<u8> {
        for _ in 0..3 {
            let r = self.call_retry(F_REPROG_CONTROLS_V4, 2, &cid.to_be_bytes())?;
            if r.len() < 5 {
                return Err(HubError::Protocol("割り当て報告の応答が短い".into()));
            }
            if u16::from_be_bytes([r[0], r[1]]) == cid {
                return Ok(r[2]);
            }
        }
        Err(HubError::Protocol(
            "割り当て報告の CID が一致しない".into(),
        ))
    }

    /// REPROG CONTROLS V4: 割り当て報告を書き込む (fn3)。
    /// 形式は fn2 の応答と対称 (実機確認 2026-11-19: 往復成功)。
    pub fn set_control_reporting(&self, cid: u16, flags: u8, tid: u16) -> HubResult<()> {
        let mut p = cid.to_be_bytes().to_vec();
        p.push(flags);
        p.extend_from_slice(&tid.to_be_bytes());
        self.call_retry(F_REPROG_CONTROLS_V4, 3, &p)?;
        Ok(())
    }

    /// 割り当て先だけを変える (フラグは現在の値を保つ読み替え書き)。
    /// フラグ読み (fn2) も書き込み (fn3) も call_retry で行い、
    /// 一時的な無応答では失敗しないようにする。
    pub fn set_control_task(&self, cid: u16, tid: u16) -> HubResult<()> {
        let flags = self.current_flags(cid)?;
        self.set_control_reporting(cid, flags, tid)
    }

    /// 割り当て先と divert (転送) をまとめて書き込む (fn2 読み替え書き)。
    /// キーボードの特殊キーは割り当て先を書き換えただけでは動作が変わらず、
    /// divert を有効にして押下イベントをホスト側が受け取る必要がある
    /// (実機確認 2026-11-20、K860 の検索キー)。マウスのボタン同士の
    /// 割り当てはファーム側で置換されるため divert は不要。
    pub fn set_control_task_and_divert(&self, cid: u16, tid: u16, divert: bool) -> HubResult<()> {
        // 書き込み後に読み戻し、割り当て先と divert が意図どおりに
        // なったか確かめる。一致しなければ書き直す (最大3回)。
        // 実機 (MX Ergo, 2026-11-30): キー割り当てを既定に戻しても
        // divert 解除がその場では効かず、アプリ再起動まで戻らなかった。
        for _ in 0..3 {
            let flags = self.current_flags(cid)?;
            self.set_control_reporting(cid, divert_flags(flags, divert), tid)?;
            let (got_flags, got_tid) = self.control_reporting(cid)?;
            if got_tid == tid && (got_flags & 0x01 != 0) == divert {
                return Ok(());
            }
        }
        Err(HubError::Protocol(
            "割り当ての読み戻しが一致しない".into(),
        ))
    }
}

/// fn3 のフラグバイトにおける divert の読み替え。bit0 が
/// temporaryDiverted の値、bit1 が changeTemporaryDivert で、bit0 を
/// 変更するときは bit1 を一緒に立てる (実機確認 2026-11-20: 立てると
/// 読み戻しが 0x01 になり、押下が divertedButtonsEvent で届いた)。
/// それ以外のビットは現在の値を保つ。
fn divert_flags(current: u8, divert: bool) -> u8 {
    if divert {
        current | 0x03
    } else {
        (current & !0x01) | 0x02
    }
}

/// REPROG CONTROLS V4 (0x1B04) のコントロール 1 件 (fn1 の情報)。
/// `raw` は末尾バイト列 (先頭がフラグ、残りは位置など解釈前の値)。
#[derive(Clone, Debug, PartialEq)]
pub struct ReprogControl {
    pub cid: u16,
    pub tid: u16,
    pub raw: Vec<u8>,
}

impl ReprogControl {
    /// divert (転送) ができるコントロールか。fn1 フラグ (raw[0]) の
    /// bit5 が根拠 (公開仕様のフラグ定義。K860 の検索キーは 0x7A で
    /// bit5 が立っていた)。
    pub fn divertable(&self) -> bool {
        self.raw.first().is_some_and(|f| f & 0x20 != 0)
    }
}

/// よく知られた CID の表示名 (HID++ の公開仕様にあるマウスボタンの ID)。
/// 表に無いものは `None` (呼び出し側で「コントロール XXXX」と出す)。
/// Logitech 公開のコントロール一覧に基づく名前。それ以外は推測で増やさない。
pub fn control_name(cid: u16) -> Option<&'static str> {
    Some(match cid {
        0x000A => "電卓キー",
        0x0034 => "Fnキー",
        0x0050 => "左ボタン",
        0x0051 => "右ボタン",
        0x0052 => "中ボタン",
        0x0053 => "戻るボタン",
        0x0056 => "進むボタン",
        0x005B => "ホイール左傾け",
        0x005D => "ホイール右傾け",
        0x006E => "デスクトップ表示",
        0x006F => "画面ロック",
        0x00BF => "画面キャプチャ",
        0x00C7 => "画面の明るさ－",
        0x00C8 => "画面の明るさ＋",
        0x00D1 => "接続先1キー",
        0x00D2 => "接続先2キー",
        0x00D3 => "接続先3キー",
        0x00D4 => "検索キー",
        0x00D7 => "ジェスチャーボタン",
        0x00DE => "Fロック",
        0x00E0 => "タスクビュー",
        0x00E4 => "前の曲",
        0x00E5 => "再生/一時停止",
        0x00E6 => "次の曲",
        0x00E7 => "ミュート",
        0x00E8 => "音量－",
        0x00E9 => "音量＋",
        0x00EA => "メニューキー",
        0x00EB => "右キー",
        0x00EC => "左キー",
        0x00ED => "DPI切替ボタン",
        0x0100 => "アプリ切替キー",
        0x0101 => "Fn切替キー",
        _ => return None,
    })
}

/// コントロールの表示名 (名前表 → 汎用表記)。
fn control_label(cid: u16) -> String {
    control_name(cid)
        .map(str::to_string)
        .unwrap_or_else(|| format!("コントロール {cid:04X}"))
}

// ------------------------------------------------------------------ プローブ

/// scan 用: スロットに機器がいるかを調べ、名札情報を返す。
#[derive(Clone, Debug)]
pub struct ProbedDevice {
    pub slot: u8,
    pub name: String,
    pub kind: DeviceKind,
    pub firmware: Option<String>,
    pub battery: Option<Battery>,
}

pub fn probe_slot(ch: &Arc<Channel>, slot: u8) -> Option<ProbedDevice> {
    let s = Session::new(ch.clone(), slot);
    s.feature_map().ok()?;
    let (name, kind) = s
        .device_name_kind()
        .unwrap_or_else(|_| (format!("Logitech デバイス {slot}"), DeviceKind::Other));
    Some(ProbedDevice {
        slot,
        name,
        kind,
        firmware: s.firmware().ok(),
        battery: s.battery().ok(),
    })
}

// ------------------------------------------------------------------ ドライバ

pub struct HidppDriver {
    session: Arc<Session>,
    info: Mutex<DeviceInfo>,
    /// 0x1B04 のコントロール一覧 (open 時に 1 回だけ読む。無ければ空)。
    controls: Vec<ReprogControl>,
    /// マウスボタンへのキー割り当て (割り当て元 CID → 疑似タスク ID)。
    /// 割り当てたキーはファーム側に残らない情報なのでドライバが保持し、
    /// read() でファームの報告 (割り当て先 = 自分自身 + divert) と
    /// 突き合わせて返す。
    key_assign: Mutex<HashMap<u16, i64>>,
    /// divert イベントの受信キュー (リスナースレッドが詰める)。
    events: Arc<Mutex<VecDeque<DivertEvent>>>,
    /// 起床通知の即時復元の共有状態 (保存済みポインタ速度など)。
    wake: Arc<WakeShared>,
    /// リスナースレッドの停止フラグとハンドル (Drop で止める)。
    /// long コレクション用と short コレクション (0x41 専用) 用の 2 本。
    listener_stop: Arc<AtomicBool>,
    listener: Option<std::thread::JoinHandle<()>>,
    short_listener: Option<std::thread::JoinHandle<()>>,
    /// Fロック固定の共有状態と監視スレッド (Drop で止める)。
    fn_pin: Arc<FnPin>,
    watchdog_stop: Arc<AtomicBool>,
    watchdog: Option<std::thread::JoinHandle<()>>,
}

/// Fロック固定の共有状態 (apply と監視スレッドが触る)。
struct FnPin {
    enabled: AtomicBool,
    /// 固定する Fn 切替の状態 (true = F キー優先)。
    target: AtomicBool,
}

/// 監視スレッドの判断: 固定が有効で現在の状態が固定先と違えば、
/// 書き戻すべき状態を返す。
fn pin_action(enabled: bool, target: bool, current: bool) -> Option<bool> {
    if enabled && current != target {
        Some(target)
    } else {
        None
    }
}

/// 起床通知を受けたときの即時復元の共有状態 (リスナースレッドと
/// ドライバが触る)。
struct WakeShared {
    session: Arc<Session>,
    /// 最後に読めた/適用したポインタ速度。スリープで既定に戻るため、
    /// 起床通知の直後に開き直し・全読み直しを待たず直接書き戻す。
    pointer_speed: Mutex<Option<f32>>,
    fn_pin: Arc<FnPin>,
    /// 即時復元の後に呼ぶ通知 (ストア側の非同期フルリロード用)。
    on_woke: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 直近の起床処理時刻 (0x41 と 0x1D4B の二重発火を 1 回に寄せる)。
    last_wake: Mutex<Option<std::time::Instant>>,
}

impl WakeShared {
    fn remember_pointer_speed(&self, v: f32) {
        *self.pointer_speed.lock().unwrap_or_else(|p| p.into_inner()) = Some(v);
    }

    /// 起床通知 1 件分。保存済みの揮発性設定を直接書き戻してから
    /// `on_woke` で知らせる (全読み直しは後段で非同期に)。
    /// デバウンス内の再通知では何もしない。
    fn handle_wake(&self) {
        {
            let mut last = self.last_wake.lock().unwrap_or_else(|p| p.into_inner());
            let now = std::time::Instant::now();
            if last.is_some_and(|t| now.duration_since(t) < std::time::Duration::from_millis(1000))
            {
                return;
            }
            *last = Some(now);
        }
        if let Some(v) = *self
            .pointer_speed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
        {
            let _ = self.session.set_pointer_speed(v);
        }
        if self.fn_pin.enabled.load(Ordering::Relaxed) {
            // Fロック固定: 固定先へ書き戻す (set_fn_swap は新鮮な
            // 読み替え書きなので、起床で構造が変わっていても安全)。
            let _ = self
                .session
                .set_fn_swap(self.fn_pin.target.load(Ordering::Relaxed));
        }
        if let Some(cb) = &self.on_woke {
            cb();
        }
    }
}

/// 起床通知フレームか。対象スロットの照合を必ず行う。
/// - long `0x11`: `0x1D4B` (WIRELESS_DEVICE_STATUS) の function 0 通知
///   (sw_id 0)。feature index が引けていない (睡眠中に開いた) 場合は
///   照合できないので false (0x41 とポーリングが保険)。
/// - short `0x10`: レシーバー通知 `0x41` (wireless link established)。
///   feature index は不要で、short コレクション側のリスナーで拾う。
fn is_wake_frame(f: &[u8], slot: u8, status_idx: Option<u8>) -> bool {
    if f.len() < 4 || f[1] != slot {
        return false;
    }
    match f[0] {
        0x10 => f[2] == 0x41,
        0x11 => status_idx == Some(f[2]) && f[3] == 0x00,
        _ => false,
    }
}

/// divert 通知フレームか (`0x1B04` の function 0 通知、sw_id 0)。
fn is_divert_frame(f: &[u8], slot: u8, reprog_idx: Option<u8>) -> bool {
    f.len() >= 4 && f[0] == 0x11 && f[1] == slot && reprog_idx == Some(f[2]) && f[3] == 0x00
}

/// 通知の受信スレッド。要求用のハンドルとは別のハンドルで
/// 読む (Windows の HID 入力は全ハンドルへ配信されるため、要求の応答を
/// 奪わない。2026-11-20 の logidiv 実機確認でも、アプリ稼働中に別
/// ハンドルで通知が読めた)。
/// - 起床通知 (0x1D4B function 0 / レシーバー 0x41) は即時復元へ。
/// - 0x1B04 の function 0 通知 (divertedButtonsEvent: 押下中 CID の
///   u16 リスト) は差分にして押下/解放イベントをキューへ積む。
/// short コレクション側は reprog/status の index を None で渡し、
/// 0x41 だけを拾う。
fn divert_listener(
    dev: hidapi::HidDevice,
    slot: u8,
    reprog_idx: Option<u8>,
    status_idx: Option<u8>,
    events: Arc<Mutex<VecDeque<DivertEvent>>>,
    wake: Arc<WakeShared>,
    stop: Arc<AtomicBool>,
) {
    let mut prev: Vec<u16> = Vec::new();
    let mut buf = [0u8; 64];
    while !stop.load(Ordering::Relaxed) {
        let n = match dev.read_timeout(&mut buf, 200) {
            Ok(n) => n,
            Err(_) => continue,
        };
        if n < 4 {
            continue;
        }
        let f = &buf[..n];
        if is_wake_frame(f, slot, status_idx) {
            wake.handle_wake();
            continue;
        }
        if !is_divert_frame(f, slot, reprog_idx) {
            continue;
        }
        let mut now = Vec::new();
        for pair in f[4..].chunks_exact(2) {
            let cid = u16::from_be_bytes([pair[0], pair[1]]);
            if cid == 0 {
                break;
            }
            now.push(cid);
        }
        if now == prev {
            continue;
        }
        let mut q = events.lock().unwrap_or_else(|p| p.into_inner());
        // 暴走防止: 呼び出し側が取り出さない場合は古いものを捨てる。
        if q.len() > 256 {
            q.clear();
        }
        for cid in &now {
            if !prev.contains(cid) {
                q.push_back(DivertEvent { cid: *cid, pressed: true });
            }
        }
        for cid in &prev {
            if !now.contains(cid) {
                q.push_back(DivertEvent { cid: *cid, pressed: false });
            }
        }
        drop(q);
        prev = now;
    }
}

/// Fロック固定の監視スレッド。Fロックキーは divert できず (実機確認
/// 2026-11-20)、キーを押すと本体内部で Fn 切替 (0x40A3) の状態が
/// 反転するだけなので、固定が有効な間は状態を周期的に読み、変わって
/// いたら即座に固定先へ書き戻す。スリープ中は読みが失敗するだけで
/// 何もしない (起きた後の周期で直る)。
fn fn_lock_watchdog(session: Arc<Session>, pin: Arc<FnPin>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        // 400ms 周期。停止フラグは細かく見て Drop の join を速くする。
        for _ in 0..8 {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if !pin.enabled.load(Ordering::Relaxed) {
            continue;
        }
        let target = pin.target.load(Ordering::Relaxed);
        if let Ok(current) = session.fn_swap() {
            if pin_action(true, target, current).is_some() {
                let _ = session.set_fn_swap(target);
            }
        }
    }
}

impl Drop for HidppDriver {
    fn drop(&mut self) {
        self.listener_stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.listener.take() {
            let _ = h.join();
        }
        if let Some(h) = self.short_listener.take() {
            let _ = h.join();
        }
        self.watchdog_stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.watchdog.take() {
            let _ = h.join();
        }
    }
}

pub fn open(
    dev: hidapi::HidDevice,
    info: DeviceInfo,
    slot: u8,
    listener_dev: Option<hidapi::HidDevice>,
    short_listener_dev: Option<hidapi::HidDevice>,
    on_woke: Option<Arc<dyn Fn() + Send + Sync>>,
) -> HubResult<HidppDriver> {
    // HID++ long レポートは report ID 込みで 20B (他のドライバの 65B と同じ数え方)。
    let ch = Arc::new(Channel::open(dev, 20, 20));
    let session = Arc::new(Session::new(ch, slot));
    let fn_pin = Arc::new(FnPin {
        enabled: AtomicBool::new(false),
        target: AtomicBool::new(false),
    });
    let wake = Arc::new(WakeShared {
        session: session.clone(),
        pointer_speed: Mutex::new(None),
        fn_pin: fn_pin.clone(),
        on_woke,
        last_wake: Mutex::new(None),
    });
    let mut drv = HidppDriver {
        session,
        info: Mutex::new(info),
        controls: Vec::new(),
        key_assign: Mutex::new(HashMap::new()),
        events: Arc::new(Mutex::new(VecDeque::new())),
        wake,
        listener_stop: Arc::new(AtomicBool::new(false)),
        listener: None,
        short_listener: None,
        fn_pin,
        watchdog_stop: Arc::new(AtomicBool::new(false)),
        watchdog: None,
    };
    // 名札を実機情報で埋め直す (取れなければ scan 時点のまま)。
    if let Ok((name, kind)) = drv.session.device_name_kind() {
        let mut i = drv.info.lock().unwrap_or_else(|p| p.into_inner());
        if !name.is_empty() {
            i.name = name;
        }
        i.kind = kind;
    }
    if let Ok(fw) = drv.session.firmware() {
        drv.info.lock().unwrap_or_else(|p| p.into_inner()).firmware = Some(fw);
    }
    if let Ok(controls) = drv.session.reprog_controls() {
        // キーボードの特殊キーは、割り当て済みの間だけ divert が要る
        // (一時 divert はホストが受け取る前提の仕組み)。open の時点で
        // カスタム割り当て済みの divert 可能キーを読み直し、divert が
        // 落ちていれば入れ直す (アプリ再起動やデバイス再接続で割り当て
        // 表示だけが残る状態を防ぐ)。
        let kind = drv.info.lock().unwrap_or_else(|p| p.into_inner()).kind;
        if kind == DeviceKind::Keyboard {
            for c in &controls {
                if !c.divertable() {
                    continue;
                }
                if let Ok((flags, tid)) = drv.session.control_reporting(c.cid) {
                    if tid != 0 && tid != c.cid && flags & 0x01 == 0 {
                        let _ = drv
                            .session
                            .set_control_reporting(c.cid, flags | 0x03, tid);
                    }
                }
            }
        }
        drv.controls = controls;
    }
    // 通知リスナーを張る。divert イベント (割り当て先の動作はホスト側が
    // 実行する。キーボードの特殊キーとマウスボタンのキー割り当てが対象) と
    // 起床通知 (0x1D4B / 0x41) の両方を拾う。controls が空でも、睡眠中に
    // 開いて feature index が引けなくても張る — 0x41 は index 不要で、
    // 起床後の書き戻しはその時点で feature 表を引き直して行える。
    // リスナー用ハンドルが無い場合は通知が届かないだけで、起床検知は
    // ポーリング (保険) に落ちる。
    let kind = drv.info.lock().unwrap_or_else(|p| p.into_inner()).kind;
    let (reprog_idx, status_idx) = match drv.session.feature_map() {
        Ok(map) => (
            map.get(&F_REPROG_CONTROLS_V4).copied(),
            map.get(&F_WIRELESS_DEVICE_STATUS).copied(),
        ),
        Err(_) => (None, None),
    };
    if let Some(ldev) = listener_dev {
        let events = drv.events.clone();
        let stop = drv.listener_stop.clone();
        let wake = drv.wake.clone();
        drv.listener = Some(std::thread::spawn(move || {
            divert_listener(ldev, slot, reprog_idx, status_idx, events, wake, stop)
        }));
    }
    if let Some(sdev) = short_listener_dev {
        // short コレクション (usage 1) は 0x41 専用。divert と 0x1D4B は
        // long コレクション側で拾う。
        let events = drv.events.clone();
        let stop = drv.listener_stop.clone();
        let wake = drv.wake.clone();
        drv.short_listener = Some(std::thread::spawn(move || {
            divert_listener(sdev, slot, None, None, events, wake, stop)
        }));
    }
    // Fロック固定の監視スレッド (キーボード + Fn 切替がある場合だけ)。
    // 固定が無効な間は周期が空回りするだけで、デバイスには触らない。
    if kind == DeviceKind::Keyboard && drv.session.fn_feature().is_some() {
        let session = drv.session.clone();
        let pin = drv.fn_pin.clone();
        let stop = drv.watchdog_stop.clone();
        drv.watchdog = Some(std::thread::spawn(move || {
            fn_lock_watchdog(session, pin, stop)
        }));
    }
    Ok(drv)
}

/// マウスボタンへのキーボードキー割り当てに使う疑似タスク ID。
/// 実在の CID と衝突しない 0x8000 番台に Windows の VK コードを埋め込む。
/// ファームへは書かず、割り当て先を自分自身にして divert を立て、押下を
/// ホスト側 (device-hub の divert 実行) がキー入力として送る
/// (キーボード特殊キーのカスタム割り当てと同じ方式)。
pub const KEY_TASK_BASE: u16 = 0x8000;

/// VK コード → キー割り当ての選択肢の値 (疑似タスク ID)。
fn key_task_choice(vk: u16) -> i64 {
    (KEY_TASK_BASE | vk) as i64
}

/// 選択肢の値がキー割り当て (疑似タスク ID) か。
fn is_key_task(choice: i64) -> bool {
    (KEY_TASK_BASE as i64..KEY_TASK_BASE as i64 + 0x100).contains(&choice)
}

/// キー割り当ての選択肢一覧 (英字・数字・Space 等・矢印・F1-F24・
/// 修飾キー・記号・テンキー・日本語入力キー)。
fn key_choices() -> Vec<ChoiceOpt> {
    let mut out = Vec::new();
    for vk in 0x41u16..=0x5A {
        // A-Z
        out.push(ChoiceOpt::new(
            key_task_choice(vk),
            format!("キー: {}", (vk as u8) as char),
        ));
    }
    for vk in 0x30u16..=0x39 {
        // 0-9
        out.push(ChoiceOpt::new(
            key_task_choice(vk),
            format!("キー: {}", (vk as u8) as char),
        ));
    }
    for (vk, name) in [
        (0x20, "Space"),
        (0x0D, "Enter"),
        (0x1B, "Esc"),
        (0x09, "Tab"),
        (0x08, "Backspace"),
        (0x2E, "Delete"),
        (0x2D, "Insert"),
        (0x25, "←"),
        (0x26, "↑"),
        (0x27, "→"),
        (0x28, "↓"),
        (0x24, "Home"),
        (0x23, "End"),
        (0x21, "PageUp"),
        (0x22, "PageDown"),
    ] {
        out.push(ChoiceOpt::new(
            key_task_choice(vk),
            format!("キー: {name}"),
        ));
    }
    for i in 0..12u16 {
        // F1-F12
        out.push(ChoiceOpt::new(
            key_task_choice(0x70 + i),
            format!("キー: F{}", i + 1),
        ));
    }
    for i in 0..12u16 {
        // F13-F24
        out.push(ChoiceOpt::new(
            key_task_choice(0x7C + i),
            format!("キー: F{}", i + 13),
        ));
    }
    for (vk, name) in [
        // 修飾キー (ボタンを押している間ホールドされる)。
        (0xA2, "左 Ctrl"),
        (0xA3, "右 Ctrl"),
        (0xA0, "左 Shift"),
        (0xA1, "右 Shift"),
        (0xA4, "左 Alt"),
        (0xA5, "右 Alt"),
        (0x5B, "左 Win"),
        (0x5C, "右 Win"),
        // ロック・制御キー。
        (0x14, "Caps Lock"),
        (0x90, "Num Lock"),
        (0x91, "Scroll Lock"),
        (0x13, "Pause"),
        // 記号キー (日本語配列で入力される文字で表記)。
        (0xBD, "-"),
        (0xBB, ";"),
        (0xBA, ":"),
        (0xC0, "@"),
        (0xDB, "["),
        (0xDD, "]"),
        (0xDC, "\\"),
        (0xDE, "^"),
        (0xBC, ","),
        (0xBE, "."),
        (0xBF, "/"),
        // 日本語入力キー。
        (0x1D, "無変換"),
        (0x1C, "変換"),
        (0x19, "半角/全角"),
    ] {
        out.push(ChoiceOpt::new(
            key_task_choice(vk),
            format!("キー: {name}"),
        ));
    }
    for vk in 0x60u16..=0x69 {
        // テンキー 0-9
        out.push(ChoiceOpt::new(
            key_task_choice(vk),
            format!("キー: テンキー{}", vk - 0x60),
        ));
    }
    for (vk, name) in [
        (0x6A, "テンキー *"),
        (0x6B, "テンキー +"),
        (0x6D, "テンキー -"),
        (0x6E, "テンキー ."),
        (0x6F, "テンキー /"),
    ] {
        out.push(ChoiceOpt::new(
            key_task_choice(vk),
            format!("キー: {name}"),
        ));
    }
    out
}

/// 選択肢の値 → 実際に書くタスク ID。選択肢の 0 は「既定」を表すが、実機
/// (MX Ergo, 2026-11-19) では tid=0 の書き込みはエラーにならないのに
/// 無視され、既存の割り当てが残り続けることを確認した。既定に戻すには
/// そのコントロール自身の CID を書く (本来の動作になる)。
fn task_for_choice(cid: u16, choice: i64) -> u16 {
    if choice == 0 {
        cid
    } else {
        choice as u16
    }
}

/// 実タスク ID → 表示する選択肢の値。未割り当て (0) と自分自身への
/// 割り当てはどちらも「既定」として 0 に寄せる。
fn choice_for_task(cid: u16, tid: u16) -> i64 {
    if tid == 0 || tid == cid {
        0
    } else {
        tid as i64
    }
}

/// fn2 の報告 (フラグ, 割り当て先) → 表示する選択肢の値。
/// 「無効」(-1) は、割り当て先が自分自身で divert が立っている状態
/// (押下がホストへ転送され、ホストが何もしない = キーが効かない)。
/// 無効にできるのはキーボードの divert 可能なキーだけなので、呼び出し側が
/// `can_disable` でそれを伝える。
fn choice_for_reporting(cid: u16, flags: u8, tid: u16, can_disable: bool) -> i64 {
    if can_disable && tid == cid && flags & 0x01 != 0 {
        -1
    } else {
        choice_for_task(cid, tid)
    }
}

impl DeviceDriver for HidppDriver {
    fn info(&self) -> DeviceInfo {
        let mut i = self.info.lock().unwrap_or_else(|p| p.into_inner()).clone();
        match self.session.battery() {
            Ok(b) => {
                i.battery = Some(b);
                i.asleep = false;
            }
            Err(_) => {
                // 無線機器が応答しない = スリープ中。
                i.asleep = true;
            }
        }
        i.supported = true;
        i
    }

    fn caps(&self) -> Capabilities {
        let mut caps = Capabilities::empty();
        caps.battery = self.session.has(F_BATTERY_STATUS);
        if self.session.fn_feature().is_some() {
            let mut s = SettingSpec::toggle("fn_swap", section::KEYBOARD, "Fnキー切替");
            s.help = Some("ON で F1〜F12 を Fn なしで使います (メディアキーは Fn 同時押し)".into());
            caps.settings.push(s);
            // Fロック固定はキーボード専用 (Fロックキー自体がキーボードのキー)。
            let kind = self.info.lock().unwrap_or_else(|p| p.into_inner()).kind;
            if kind == DeviceKind::Keyboard {
                let mut p = SettingSpec::toggle("fn_lock_pin", section::KEYBOARD, "Fロック固定");
                p.help = Some(
                    "ON の間、Fロックキーで Fn 切替が変わっても自動で元に戻します (このアプリが起動している間だけ)"
                        .into(),
                );
                caps.settings.push(p);
            }
        }
        if self.session.has(F_POINTER_SPEED) {
            caps.settings.push(SettingSpec::slider(
                "pointer_speed",
                section::SENSOR,
                "ポインタ速度",
                0.2,
                3.0,
                0.05,
                "倍",
            ));
        }
        // ボタン・キーの割り当て (0x1B04)。選択肢は自機のコントロール一覧 +
        // 「既定」。値 = 割り当て先の CID (0 = 既定)。キーボードの divert
        // 可能なキーには「無効」(-1) も出す (divert してホストが飲み込む)。
        if !self.controls.is_empty() {
            let kind = self.info.lock().unwrap_or_else(|p| p.into_inner()).kind;
            let sec = if kind == DeviceKind::Keyboard {
                section::KEYBOARD
            } else {
                section::CLICK
            };
            let mut options = vec![ChoiceOpt::new(0, "既定")];
            options.extend(
                self.controls
                    .iter()
                    .map(|c| ChoiceOpt::new(c.cid as i64, control_label(c.cid))),
            );
            for c in &self.controls {
                let can_disable = kind == DeviceKind::Keyboard && c.divertable();
                let mut opts = options.clone();
                if can_disable {
                    opts.insert(1, ChoiceOpt::new(-1, "無効"));
                }
                if kind == DeviceKind::Mouse {
                    // マウスボタンにはキーボードのキーも割り当てられる
                    // (divert + ホスト実行。ファーム置換ではない)。
                    opts.extend(key_choices());
                }
                let mut s = SettingSpec::choice(
                    &format!("reprog_{:04x}", c.cid),
                    sec,
                    &format!("{} の割り当て", control_label(c.cid)),
                    opts,
                );
                if can_disable {
                    s.help = Some(
                        "「無効」は押しても何も起きなくします (このアプリが起動している間だけ)"
                            .into(),
                    );
                }
                if kind == DeviceKind::Mouse {
                    s.help = Some(
                        "「キー: …」の割り当ては、このアプリが起動している間だけ効きます"
                            .into(),
                    );
                }
                caps.settings.push(s);
            }
        }
        caps
    }

    fn read(&self) -> HubResult<DeviceState> {
        let mut settings = BTreeMap::new();
        if let Ok(v) = self.session.fn_swap() {
            settings.insert("fn_swap".to_string(), SettingValue::Bool(v));
            settings.insert(
                "fn_lock_pin".to_string(),
                SettingValue::Bool(self.fn_pin.enabled.load(Ordering::Relaxed)),
            );
        }
        if let Ok(v) = self.session.pointer_speed() {
            // 起床通知の即時書き戻し用に覚えておく (読めなかったときは
            // 前の値を保つ — 睡眠中の部分的な読みで消さない)。
            self.wake.remember_pointer_speed(v);
            settings.insert("pointer_speed".to_string(), SettingValue::Num(v));
        }
        let kind = self.info.lock().unwrap_or_else(|p| p.into_inner()).kind;
        for c in &self.controls {
            if let Ok((flags, tid)) = self.session.control_reporting(c.cid) {
                let can_disable = kind == DeviceKind::Keyboard && c.divertable();
                let mut choice = choice_for_reporting(c.cid, flags, tid, can_disable);
                if kind == DeviceKind::Mouse {
                    // キー割り当て中は、ファームの報告 (割り当て先 = 自分
                    // 自身 + divert) からはどのキーか分からないため、
                    // ドライバが覚えている選択肢を返す。報告と食い違う
                    // 記憶 (divert が落ちている等) は捨てる。
                    let diverted = flags & 0x01 != 0;
                    let mut map = self.key_assign.lock().unwrap_or_else(|p| p.into_inner());
                    if diverted && tid == c.cid {
                        if let Some(&kc) = map.get(&c.cid) {
                            choice = kc;
                        }
                    } else {
                        map.remove(&c.cid);
                    }
                }
                settings.insert(
                    format!("reprog_{:04x}", c.cid),
                    SettingValue::Choice(choice),
                );
            }
        }
        Ok(DeviceState {
            profile: ProfileState {
                active: 0,
                names: vec![],
            },
            settings,
            mouse: None,
            keyboard: None,
            lighting: BTreeMap::new(),
            peq: None,
        })
    }

    fn apply(&self, change: &Change) -> HubResult<()> {
        match change {
            Change::Setting { id, value } => match id.as_str() {
                "fn_swap" => {
                    let on = value.as_bool();
                    let r = self.session.set_fn_swap(on);
                    if r.is_ok() {
                        // アプリから切り替えたら、それが新しい固定先になる。
                        self.fn_pin.target.store(on, Ordering::Relaxed);
                    }
                    r
                }
                "fn_lock_pin" => {
                    let on = value.as_bool();
                    if on {
                        // 固定先は有効化した時点のデバイス状態に合わせる。
                        if let Ok(cur) = self.session.fn_swap() {
                            self.fn_pin.target.store(cur, Ordering::Relaxed);
                        }
                    }
                    self.fn_pin.enabled.store(on, Ordering::Relaxed);
                    Ok(())
                }
                "pointer_speed" => {
                    let v = value.as_num();
                    let r = self.session.set_pointer_speed(v);
                    if r.is_ok() {
                        self.wake.remember_pointer_speed(v);
                    }
                    r
                }
                _ => {
                    // reprog_{cid:04x} = ボタン・キーの割り当て変更。
                    let cid = id
                        .strip_prefix("reprog_")
                        .and_then(|h| u16::from_str_radix(h, 16).ok())
                        .ok_or(HubError::Unsupported("その設定"))?;
                    let choice = value.as_choice();
                    // キーボードの divert 可能なキーは、カスタム割り当て時に
                    // divert も有効にしないと押下がホストに届かず動作が
                    // 変わらない (実機確認 2026-11-20)。既定に戻すときは
                    // divert も解除する。「無効」(-1) は割り当て先を自分自身
                    // にして divert を立て、押下をホストが飲み込む形にする。
                    // マウス側はファームが置換するため従来どおり割り当て
                    // だけを書く。
                    let kind = self.info.lock().unwrap_or_else(|p| p.into_inner()).kind;
                    let divertable = self
                        .controls
                        .iter()
                        .find(|c| c.cid == cid)
                        .is_some_and(|c| c.divertable());
                    if is_key_task(choice) {
                        // キー割り当て: 割り当て先を自分自身にして divert
                        // を立て、押下はホスト側がキーとして送る。
                        self.key_assign
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .insert(cid, choice);
                        self.session.set_control_task_and_divert(cid, cid, true)
                    } else if kind == DeviceKind::Keyboard && divertable {
                        if choice == -1 {
                            self.session.set_control_task_and_divert(cid, cid, true)
                        } else {
                            self.session.set_control_task_and_divert(
                                cid,
                                task_for_choice(cid, choice),
                                choice != 0,
                            )
                        }
                    } else {
                        // マウスボタン: キー以外の割り当てはファーム側で
                        // 実行させるため、divert は必ず落として書く。
                        // divert が立ったままだと押下がホストへ転送され、
                        // 既定 (0) では受け手の表に無くボタンが効かなく
                        // なる (実機確認 2026-11-30: 既定で効かず、
                        // 「戻るボタン」の明示指定でのみ効いた。前セッ
                        // ションのキー割り当てが残した divert を、この
                        // セッションの記憶だけで落とすか決めてはいけない)。
                        self.key_assign
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .remove(&cid);
                        self.session.set_control_task_and_divert(
                            cid,
                            task_for_choice(cid, choice),
                            false,
                        )
                    }
                }
            },
            _ => Err(HubError::Unsupported("その変更")),
        }
    }

    fn battery(&self) -> HubResult<Battery> {
        self.session.battery()
    }

    fn take_divert_events(&self) -> Vec<DivertEvent> {
        let mut q = self.events.lock().unwrap_or_else(|p| p.into_inner());
        q.drain(..).collect()
    }
}

// ------------------------------------------------------------------ テスト

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(slot: u8, feat: u8, func: u8, params: &[u8]) -> Vec<u8> {
        let mut f = vec![0x11, slot, feat, func];
        f.extend_from_slice(params);
        f.resize(20, 0);
        f
    }

    /// FEATURE_SET 発見の往復を積んだモックセッション。
    /// features: ROOT, FEATURE_SET(1), BATTERY(0x1000), FN(0x40A3)
    fn mock_session(slot: u8) -> (Session, Arc<Channel>) {
        let ch = Arc::new(Channel::mock());
        // ROOT getFeature(FEATURE_SET) → index 1
        ch.mock_reply(&frame(slot, 0, SW_ID, &[1, 0]));
        // FEATURE_SET getCount → 5 (index 0 は ROOT)
        ch.mock_reply(&frame(slot, 1, SW_ID, &[5]));
        // getFeatureID(0..5)
        ch.mock_reply(&frame(slot, 1, 0x10 | SW_ID, &[0x00, 0x00, 0]));
        ch.mock_reply(&frame(slot, 1, 0x10 | SW_ID, &[0x00, 0x01, 0]));
        ch.mock_reply(&frame(slot, 1, 0x10 | SW_ID, &[0x10, 0x00, 0]));
        ch.mock_reply(&frame(slot, 1, 0x10 | SW_ID, &[0x40, 0xA3, 0]));
        ch.mock_reply(&frame(slot, 1, 0x10 | SW_ID, &[0x00, 0x03, 0]));
        (Session::new(ch.clone(), slot), ch)
    }

    #[test]
    fn feature_discovery() {
        let (s, _ch) = mock_session(2);
        let map = s.feature_map().unwrap();
        assert_eq!(map[&F_FEATURE_SET], 1);
        assert_eq!(map[&F_BATTERY_STATUS], 2);
        assert_eq!(map[&F_K375S_FN_INVERSION], 3);
        assert!(s.has(F_BATTERY_STATUS));
        assert!(!s.has(F_POINTER_SPEED));
    }

    #[test]
    fn battery_parse() {
        let (s, ch) = mock_session(1);
        s.feature_map().unwrap();
        ch.mock_reply(&frame(1, 2, SW_ID, &[85, 50, 1]));
        let b = s.battery().unwrap();
        assert_eq!(b.percent, Some(85));
        assert!(b.charging);
    }

    #[test]
    fn firmware_via_entity_list() {
        let (s, ch) = mock_session(1);
        s.feature_map().unwrap();
        // FW はモック表の index 4。fn0 = エンティティ数 3。
        ch.mock_reply(&frame(1, 4, SW_ID, &[3]));
        // fn1: [kind][名前 3B][major][minor][build]。entity 0 は kind 1 (候補)、
        // entity 1 は kind 0 (メイン "MPK" 16.0.16) → こちらが返る。
        ch.mock_reply(&frame(1, 4, 0x10 | SW_ID, &[1, b'B', b'L', b'1', 9, 0, 0, 16]));
        ch.mock_reply(&frame(1, 4, 0x10 | SW_ID, &[0, b'M', b'P', b'K', 16, 0, 0, 16]));
        assert_eq!(s.firmware().unwrap(), "MPK 16.0.16");
    }

    #[test]
    fn fn_swap_roundtrip() {
        let (s, ch) = mock_session(1);
        s.feature_map().unwrap();
        // 状態は param[1]。[00 01 01 01] = 切替 ON。
        ch.mock_reply(&frame(1, 3, SW_ID, &[0, 1, 1, 1]));
        assert!(s.fn_swap().unwrap());
        // set は構造を読んでから param[1] だけ差し替えて書き戻す。
        ch.mock_reply(&frame(1, 3, SW_ID, &[0, 1, 1, 1]));
        ch.mock_reply(&frame(1, 3, 0x10 | SW_ID, &[0, 0, 1, 1]));
        s.set_fn_swap(false).unwrap();
        let sent = ch.mock_sent();
        let last = sent.last().unwrap();
        // [0x11][slot][feature=3][func=0x17][構造 4B: param[1]=0]
        assert_eq!(&last[..8], &[0x11, 1, 3, 0x10 | SW_ID, 0, 0, 1, 1]);
    }

    /// 0x1B04 が index 5 にあるモックセッション (フィーチャー表は構築済み)。
    fn mock_session_reprog(slot: u8) -> (Session, Arc<Channel>) {
        let ch = Arc::new(Channel::mock());
        ch.mock_reply(&frame(slot, 0, SW_ID, &[1, 0]));
        ch.mock_reply(&frame(slot, 1, SW_ID, &[6]));
        ch.mock_reply(&frame(slot, 1, 0x10 | SW_ID, &[0x00, 0x00, 0]));
        ch.mock_reply(&frame(slot, 1, 0x10 | SW_ID, &[0x00, 0x01, 0]));
        ch.mock_reply(&frame(slot, 1, 0x10 | SW_ID, &[0x10, 0x00, 0]));
        ch.mock_reply(&frame(slot, 1, 0x10 | SW_ID, &[0x40, 0xA3, 0]));
        ch.mock_reply(&frame(slot, 1, 0x10 | SW_ID, &[0x00, 0x03, 0]));
        ch.mock_reply(&frame(slot, 1, 0x10 | SW_ID, &[0x1B, 0x04, 0]));
        let s = Session::new(ch.clone(), slot);
        s.feature_map().unwrap();
        (s, ch)
    }

    #[test]
    fn reprog_controls_parse() {
        // 実機 (MX Ergo) で採取したフレームで検証する。0x1B04 は index 5。
        let (s, ch) = mock_session_reprog(4);
        ch.mock_reply(&frame(4, 5, SW_ID, &[2]));
        ch.mock_reply(&frame(
            4,
            5,
            0x10 | SW_ID,
            &[0x00, 0x50, 0x00, 0x38, 0x11, 0x00, 0x01, 0x01],
        ));
        ch.mock_reply(&frame(
            4,
            5,
            0x10 | SW_ID,
            &[0x00, 0x52, 0x00, 0x3A, 0x71, 0x00, 0x02, 0x03, 0x01],
        ));
        let cs = s.reprog_controls().unwrap();
        assert_eq!(cs.len(), 2);
        assert_eq!(cs[0].cid, 0x0050);
        assert_eq!(cs[0].tid, 0x0038);
        assert_eq!(cs[1].cid, 0x0052);
        assert_eq!(cs[1].raw[0], 0x71);
    }

    #[test]
    fn reprog_reporting_roundtrip() {
        let (s, ch) = mock_session_reprog(4);
        // fn2: [CID][フラグ][割り当て先] (実機フレーム)。
        ch.mock_reply(&frame(4, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x01, 0x00, 0x53]));
        assert_eq!(s.control_reporting(0x0053).unwrap(), (1, 0x0053));
        // set_control_task は fn2 でフラグを読んでから fn3 で割り当て先だけ書く。
        ch.mock_reply(&frame(4, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x01, 0x00, 0x53]));
        ch.mock_reply(&frame(4, 5, 0x30 | SW_ID, &[]));
        s.set_control_task(0x0053, 0x0056).unwrap();
        let sent = ch.mock_sent();
        let last = sent.last().unwrap();
        // [0x11][slot][feature=5][func=0x37][CID][フラグ][新しい割り当て先]
        assert_eq!(
            &last[..9],
            &[0x11, 4, 5, 0x30 | SW_ID, 0x00, 0x53, 0x01, 0x00, 0x56]
        );
    }

    #[test]
    fn control_reporting_skips_mismatched_cid_echo() {
        let (s, ch) = mock_session_reprog(4);
        // 1 回目: 遅れて届いた別コントロール (0x0050) の応答。エコーが
        // 合わないので捨てて聞き直す。
        ch.mock_reply(&frame(4, 5, 0x20 | SW_ID, &[0x00, 0x50, 0x01, 0x00, 0x50]));
        // 2 回目: 対象 (0x0053) の正規の応答。
        ch.mock_reply(&frame(4, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x01, 0x00, 0x56]));
        assert_eq!(s.control_reporting(0x0053).unwrap(), (1, 0x0056));
    }

    #[test]
    fn set_control_task_retries_after_missed_reply() {
        let (s, ch) = mock_session_reprog(4);
        let base = ch.mock_sent().len();
        // fn2 の 1 回目: 通知フレームが上限 (16 枚) まで混ざって応答を取りこぼし、
        // request は Disconnected になる。call_retry が送り直す前提。
        for _ in 0..16 {
            ch.mock_reply(&frame(4, 5, 0x00, &[0x00, 0x53, 0x01, 0x00, 0x53]));
        }
        // fn2 の 2 回目で正規の応答、続いて fn3 の応答。
        ch.mock_reply(&frame(4, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x01, 0x00, 0x53]));
        ch.mock_reply(&frame(4, 5, 0x30 | SW_ID, &[]));
        s.set_control_task(0x0053, 0x0056).unwrap();
        // 送信は fn2 ×2 + fn3 ×1 で、最後は fn3 の書き込み。
        let sent = ch.mock_sent();
        assert_eq!(sent.len() - base, 3);
        let last = sent.last().unwrap();
        assert_eq!(
            &last[..9],
            &[0x11, 4, 5, 0x30 | SW_ID, 0x00, 0x53, 0x01, 0x00, 0x56]
        );
    }

    #[test]
    fn key_task_encoding() {
        // Q = VK 0x51 → 疑似タスク ID 0x8051。実在 CID や番兵 (0 / -1) と
        // 衝突しないこと。
        assert_eq!(key_task_choice(0x51), 0x8051);
        assert!(is_key_task(key_task_choice(0x51)));
        assert!(is_key_task(key_task_choice(0x20))); // Space
        assert!(!is_key_task(0));
        assert!(!is_key_task(-1));
        assert!(!is_key_task(0x0056)); // 実在 CID (進むボタン)
        assert!(!is_key_task(0x8100));
    }

    #[test]
    fn key_choices_cover_game_keys() {
        let choices = key_choices();
        let values: Vec<i64> = choices.iter().map(|c| c.value).collect();
        for vk in [0x51u16, 0x45, 0x20] {
            // Q / E / Space
            assert!(values.contains(&key_task_choice(vk)), "VK {vk:#x}");
        }
        // 値はすべて疑似タスク ID の範囲内で重複しない。
        assert!(values.iter().all(|&v| is_key_task(v)));
        let mut sorted = values.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), values.len());
    }

    #[test]
    fn default_choice_writes_own_cid() {
        // 「既定」(0) は tid=0 を書いても実機が無視するため、自身の CID に読み替える。
        assert_eq!(task_for_choice(0x0053, 0), 0x0053);
        assert_eq!(task_for_choice(0x00D4, 0), 0x00D4);
        // 具体的な割り当てはそのまま。
        assert_eq!(task_for_choice(0x0053, 0x0056), 0x0056);
    }

    #[test]
    fn own_cid_reads_back_as_default() {
        assert_eq!(choice_for_task(0x0053, 0x0000), 0);
        assert_eq!(choice_for_task(0x0053, 0x0053), 0);
        assert_eq!(choice_for_task(0x0053, 0x0056), 0x0056);
    }

    #[test]
    fn reporting_choice_maps_disabled_state() {
        // 自分自身への割り当て + divert 中 = 「無効」(-1)。
        assert_eq!(choice_for_reporting(0x00D4, 0x01, 0x00D4, true), -1);
        // divert が無ければ同じ割り当てでも「既定」。
        assert_eq!(choice_for_reporting(0x00D4, 0x00, 0x00D4, true), 0);
        // 無効にできない側 (マウス等) は divert があっても「既定」。
        assert_eq!(choice_for_reporting(0x0053, 0x01, 0x0053, false), 0);
        // カスタム割り当ては divert の有無によらずその値。
        assert_eq!(choice_for_reporting(0x00D4, 0x01, 0x00E5, true), 0x00E5);
        assert_eq!(choice_for_reporting(0x00D4, 0x00, 0x0000, true), 0);
    }

    #[test]
    fn pin_action_only_when_enabled_and_different() {
        // 固定が有効で状態がずれていれば固定先を書き戻す。
        assert_eq!(pin_action(true, true, false), Some(true));
        assert_eq!(pin_action(true, false, true), Some(false));
        // 状態が一致していれば何もしない。
        assert_eq!(pin_action(true, true, true), None);
        assert_eq!(pin_action(true, false, false), None);
        // 固定が無効なら状態がずれていても何もしない。
        assert_eq!(pin_action(false, true, false), None);
        assert_eq!(pin_action(false, false, true), None);
    }

    #[test]
    fn divert_flags_math() {
        // 有効化: 値 (bit0) と変更ビット (bit1) を両方立てる。
        assert_eq!(divert_flags(0x00, true), 0x03);
        // 解除: 値を落として変更ビットだけ立てる。
        assert_eq!(divert_flags(0x01, false), 0x02);
        assert_eq!(divert_flags(0x00, false), 0x02);
        // 無関係のビットは保つ。
        assert_eq!(divert_flags(0x20, true), 0x23);
        assert_eq!(divert_flags(0x21, false), 0x22);
    }

    #[test]
    fn divertable_comes_from_fn1_flags() {
        // K860 の検索キー (実機採取): フラグ 0x7A は bit5 が立つ。
        let kb = ReprogControl { cid: 0x00D4, tid: 0x00B1, raw: vec![0x7A, 0x06] };
        assert!(kb.divertable());
        // MX Ergo の左ボタン (実機採取): フラグ 0x11 は bit5 が落ちる。
        let ms = ReprogControl { cid: 0x0050, tid: 0x0038, raw: vec![0x11, 0x00] };
        assert!(!ms.divertable());
    }

    #[test]
    fn set_control_task_and_divert_writes_divert_bits() {
        let (s, ch) = mock_session_reprog(1);
        // mock_sent にはセッション構築時の要求も入るため、開始位置を基準にする。
        let base = ch.mock_sent().len();
        // 有効化: fn2 (フラグ 0x00) → fn3 はフラグ 0x03 で書く →
        // 読み戻し (フラグ 0x01・割り当て先一致) で確認。
        ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0xD4, 0x00, 0x00, 0x0A]));
        ch.mock_reply(&frame(1, 5, 0x30 | SW_ID, &[]));
        ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0xD4, 0x01, 0x00, 0xE5]));
        s.set_control_task_and_divert(0x00D4, 0x00E5, true).unwrap();
        let sent = ch.mock_sent();
        assert_eq!(
            &sent[base + 1][..9],
            &[0x11, 1, 5, 0x30 | SW_ID, 0x00, 0xD4, 0x03, 0x00, 0xE5]
        );
        // 解除: fn2 (フラグ 0x01) → fn3 はフラグ 0x02 で書く →
        // 読み戻し (フラグ 0x00・割り当て先一致) で確認。
        ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0xD4, 0x01, 0x00, 0xE5]));
        ch.mock_reply(&frame(1, 5, 0x30 | SW_ID, &[]));
        ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0xD4, 0x00, 0x00, 0xD4]));
        s.set_control_task_and_divert(0x00D4, 0x00D4, false).unwrap();
        let sent = ch.mock_sent();
        assert_eq!(
            &sent[base + 4][..9],
            &[0x11, 1, 5, 0x30 | SW_ID, 0x00, 0xD4, 0x02, 0x00, 0xD4]
        );
    }

    #[test]
    fn set_control_task_and_divert_retries_until_readback_matches() {
        let (s, ch) = mock_session_reprog(1);
        // 1回目: 書き込んでも読み戻しでは divert が立ったまま → 書き直す。
        ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x01, 0x00, 0x53]));
        ch.mock_reply(&frame(1, 5, 0x30 | SW_ID, &[]));
        ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x01, 0x00, 0x53]));
        // 2回目: 読み戻しで解除を確認できる。
        ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x01, 0x00, 0x53]));
        ch.mock_reply(&frame(1, 5, 0x30 | SW_ID, &[]));
        ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x00, 0x00, 0x53]));
        s.set_control_task_and_divert(0x0053, 0x0053, false).unwrap();
        // fn3 が2回書かれたこと。
        let sent = ch.mock_sent();
        let writes = sent.iter().filter(|f| f[3] == (0x30 | SW_ID)).count();
        assert_eq!(writes, 2);
    }

    #[test]
    fn set_control_task_and_divert_errors_when_readback_never_matches() {
        let (s, ch) = mock_session_reprog(1);
        // 3回とも読み戻しで divert が立ったまま → エラーにする。
        for _ in 0..3 {
            ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x01, 0x00, 0x53]));
            ch.mock_reply(&frame(1, 5, 0x30 | SW_ID, &[]));
            ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x01, 0x00, 0x53]));
        }
        let e = s.set_control_task_and_divert(0x0053, 0x0053, false).unwrap_err();
        assert!(matches!(e, HubError::Protocol(_)), "{e:?}");
    }

    #[test]
    fn error_frame_maps_to_protocol_error() {
        let ch = Arc::new(Channel::mock());
        // long エラー: [0x11][slot][0xFF][feat][func][err=2]
        ch.mock_reply(&[0x11, 1, 0xFF, 0, SW_ID, 2]);
        let s = Session::new(ch, 1);
        let e = s.request(0, 0, &[0, 1]).unwrap_err();
        assert!(matches!(e, HubError::Protocol(_)), "{e:?}");
    }

    #[test]
    fn notification_frames_are_skipped() {
        let ch = Arc::new(Channel::mock());
        // 通知 (sw_id 0) を 1 枚挟んでから正規の応答。
        ch.mock_reply(&frame(1, 9, 0x00, &[1, 2, 3]));
        ch.mock_reply(&frame(1, 0, SW_ID, &[1, 0]));
        let s = Session::new(ch, 1);
        let r = s.request(0, 0, &[0, 1]).unwrap();
        assert_eq!(r[0], 1);
    }

    #[test]
    fn pointer_speed_conversion() {
        let (s, ch) = mock_session(1);
        // POINTER_SPEED はモックの表に無いので、表を直接差し込む。
        *s.features.lock().unwrap() = Some(BTreeMap::from([(F_POINTER_SPEED, 5u8)]));
        ch.mock_reply(&frame(1, 5, SW_ID, &[0x01, 0x80]));
        assert_eq!(s.pointer_speed().unwrap(), 1.5);
    }

    #[test]
    fn wake_frame_classification() {
        // MX Ergo 実測: slot 4、0x1D4B は index 4。
        let status = Some(4u8);
        // 0x1D4B function 0 通知 (sw_id 0) は起床。
        assert!(is_wake_frame(&frame(4, 4, 0x00, &[1]), 4, status));
        // 別スロット宛ては拾わない。
        assert!(!is_wake_frame(&frame(3, 4, 0x00, &[1]), 4, status));
        // 別 feature index (divert 等) の通知は起床ではない。
        assert!(!is_wake_frame(&frame(4, 5, 0x00, &[1]), 4, status));
        // function 1 や sw_id 付き (要求への応答) は起床ではない。
        assert!(!is_wake_frame(&frame(4, 4, 0x10, &[1]), 4, status));
        assert!(!is_wake_frame(&frame(4, 4, SW_ID, &[1]), 4, status));
        // index が引けていない (睡眠中に開いた) 場合は照合できない。
        assert!(!is_wake_frame(&frame(4, 4, 0x00, &[1]), 4, None));
        // レシーバー 0x41 (short) は index 不要で起床。
        assert!(is_wake_frame(&[0x10, 4, 0x41, 0x00, 0x00], 4, None));
        assert!(is_wake_frame(&[0x10, 4, 0x41, 0x00, 0x00], 4, status));
        // 0x40 (リンク喪失側) と別スロットの 0x41 は拾わない。
        assert!(!is_wake_frame(&[0x10, 4, 0x40, 0x00, 0x00], 4, None));
        assert!(!is_wake_frame(&[0x10, 3, 0x41, 0x00, 0x00], 4, None));
        // divert 通知は起床と混同しない (index が違えば divert 側)。
        assert!(is_divert_frame(&frame(4, 5, 0x00, &[0, 0x53]), 4, Some(5)));
        assert!(!is_divert_frame(&frame(4, 4, 0x00, &[1]), 4, Some(5)));
    }

    #[test]
    fn wake_writes_saved_pointer_speed_and_fn_pin_directly() {
        let (s, ch) = mock_session(4);
        // ポインタ速度 index 13 (MX Ergo 実測) と Fn 切替 index 3 を差し込む。
        *s.features.lock().unwrap() = Some(BTreeMap::from([
            (F_POINTER_SPEED, 13u8),
            (F_K375S_FN_INVERSION, 3u8),
        ]));
        let woke_count = Arc::new(Mutex::new(0usize));
        let counter = woke_count.clone();
        let wake = WakeShared {
            session: Arc::new(s),
            pointer_speed: Mutex::new(Some(1.5)),
            fn_pin: Arc::new(FnPin {
                enabled: AtomicBool::new(true),
                target: AtomicBool::new(true),
            }),
            on_woke: Some(Arc::new(move || {
                *counter.lock().unwrap() += 1;
            })),
            last_wake: Mutex::new(None),
        };
        let base = ch.mock_sent().len();
        // 応答: ポインタ速度書き込み → Fn 読み ([00 00 01 01]) → Fn 書き込み。
        ch.mock_reply(&frame(4, 13, 0x10 | SW_ID, &[]));
        ch.mock_reply(&frame(4, 3, SW_ID, &[0, 0, 1, 1]));
        ch.mock_reply(&frame(4, 3, 0x10 | SW_ID, &[0, 1, 1, 1]));
        wake.handle_wake();
        let sent = ch.mock_sent();
        // 開き直し・全読み直しなしで、最初にポインタ速度 1.5 (0x0180) を書く。
        assert_eq!(
            &sent[base][..6],
            &[0x11, 4, 13, 0x10 | SW_ID, 0x01, 0x80]
        );
        // 続いて Fロック固定先 (true) へ書き戻す。
        assert_eq!(
            &sent[base + 2][..8],
            &[0x11, 4, 3, 0x10 | SW_ID, 0, 1, 1, 1]
        );
        assert_eq!(*woke_count.lock().unwrap(), 1);
        // デバウンス内の再通知 (0x41 と 0x1D4B の二重発火) は何もしない。
        wake.handle_wake();
        assert_eq!(ch.mock_sent().len(), sent.len());
        assert_eq!(*woke_count.lock().unwrap(), 1);
    }

    #[test]
    fn wake_without_saved_values_only_notifies() {
        let (s, ch) = mock_session(4);
        let woke_count = Arc::new(Mutex::new(0usize));
        let counter = woke_count.clone();
        let wake = WakeShared {
            session: Arc::new(s),
            pointer_speed: Mutex::new(None),
            fn_pin: Arc::new(FnPin {
                enabled: AtomicBool::new(false),
                target: AtomicBool::new(false),
            }),
            on_woke: Some(Arc::new(move || {
                *counter.lock().unwrap() += 1;
            })),
            last_wake: Mutex::new(None),
        };
        let base = ch.mock_sent().len();
        wake.handle_wake();
        // 保存値が無ければ書き込みはせず、後段リロードの通知だけ出す。
        assert_eq!(ch.mock_sent().len(), base);
        assert_eq!(*woke_count.lock().unwrap(), 1);
    }
}
