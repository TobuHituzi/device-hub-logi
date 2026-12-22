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
pub const F_CHANGE_HOST: u16 = 0x1814;
pub const F_HOSTS_INFO: u16 = 0x1815;
pub const F_REPROG_CONTROLS_V4: u16 = 0x1B04;
pub const F_PERSISTENT_REMAPPABLE: u16 = 0x1C00;
pub const F_WIRELESS_DEVICE_STATUS: u16 = 0x1D4B;
pub const F_POINTER_SPEED: u16 = 0x2205;
pub const F_FN_INVERSION: u16 = 0x40A0;
pub const F_K375S_FN_INVERSION: u16 = 0x40A3;
pub const F_LOCK_KEY_STATE: u16 = 0x4220;
pub const F_DISABLE_KEYS: u16 = 0x4521;

/// 自前アプリの software ID。0 は通知用に予約。Options+ 等と応答を取り合わない値にする。
const SW_ID: u8 = 0x07;
/// 1 回の要求で読み捨てるフレーム数の上限 (通知が混ざるため)。
const MAX_FRAMES: usize = 16;
/// 応答待ち (1 フレーム分)。
const RECV_TIMEOUT_MS: i32 = 400;

/// HID++ 2.0 エラーコードの意味 (未知のコードは空)。
fn hidpp_error_meaning(code: u8) -> &'static str {
    match code {
        1 => "Unknown",
        2 => "Invalid argument",
        3 => "Out of range",
        4 => "HW error",
        5 => "Logitech internal",
        6 => "Invalid feature index",
        7 => "Invalid function ID",
        8 => "Busy",
        9 => "Unsupported",
        _ => "",
    }
}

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
        self.request_ctx(feature_idx, function, params, None)
    }

    /// フィーチャー ID 付きの HID++ 要求 1 往復。エラー文に feature ID を含めるため。
    fn request_ctx(
        &self,
        feature_idx: u8,
        function: u8,
        params: &[u8],
        feature_id: Option<u16>,
    ) -> HubResult<Vec<u8>> {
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
                    let code = data[3];
                    let msg = match feature_id {
                        Some(fid) => {
                            let meaning = hidpp_error_meaning(code);
                            if meaning.is_empty() {
                                format!(
                                    "HID++ エラー (feature 0x{fid:04X} index {feature_idx}, function {function}): code {code}"
                                )
                            } else {
                                format!(
                                    "HID++ エラー (feature 0x{fid:04X} index {feature_idx}, function {function}): code {code} ({meaning})"
                                )
                            }
                        }
                        None => format!(
                            "HID++ エラー (feature {feature_idx}, function {function}): code {code}"
                        ),
                    };
                    return Err(HubError::Protocol(msg));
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

    fn cached_feature_map(&self) -> Option<BTreeMap<u16, u8>> {
        self.features
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn invalidate_feature_map(&self) {
        *self.features.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    /// フィーチャー ID → インデックス表。初回だけ実機に聞く。
    /// 列挙は全件成功＋ROOT 照合が通ったときだけキャッシュする。
    pub fn feature_map(&self) -> HubResult<BTreeMap<u16, u8>> {
        if let Some(m) = self.cached_feature_map() {
            return Ok(m);
        }
        let mut last_err = HubError::Protocol("フィーチャーマップを取得できない".into());
        for _ in 0..3 {
            // ROOT (index 0 固定) の getFeature で FEATURE_SET のインデックスを得る。
            // 先頭の要求が Disconnected = スリープ中/不在なので即返す
            // (寝ている間の has() でタイムアウトを 3 倍にしない)。
            let root = match self.request(0, 0, &F_FEATURE_SET.to_be_bytes()) {
                Ok(r) => r,
                Err(HubError::Disconnected) => return Err(HubError::Disconnected),
                Err(e) => {
                    last_err = e;
                    continue;
                }
            };
            match self.enumerate_feature_map(root) {
                Ok(map) => {
                    *self.features.lock().unwrap_or_else(|p| p.into_inner()) =
                        Some(map.clone());
                    return Ok(map);
                }
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    /// feature_map の 1 試行ぶん: 列挙 (全件必須) → 件数/必須項目の検査 →
    /// 全件を ROOT getFeature で照合。途中で失敗したら途中結果を捨てる。
    fn enumerate_feature_map(&self, root: Vec<u8>) -> HubResult<BTreeMap<u16, u8>> {
        let fs_idx = *root
            .first()
            .ok_or_else(|| HubError::Protocol("FEATURE_SET 応答が空".into()))?;
        if fs_idx == 0 {
            return Err(HubError::Protocol(
                "FEATURE_SET が無い (HID++ 2.0 非対応?)".into(),
            ));
        }
        let count = self
            .request(fs_idx, 0, &[])?
            .first()
            .copied()
            .ok_or_else(|| HubError::Protocol("FEATURE_SET 件数応答が空".into()))?;
        if !(1..=64).contains(&count) {
            return Err(HubError::Protocol(format!(
                "FEATURE_SET 件数が不正: {count}"
            )));
        }
        let mut map = BTreeMap::new();
        for i in 0..count {
            let r = self.request(fs_idx, 1, &[i])?;
            if r.len() < 2 {
                return Err(HubError::Protocol(format!(
                    "getFeatureID({i}) 応答が短い: {}B",
                    r.len()
                )));
            }
            let id = u16::from_be_bytes([r[0], r[1]]);
            if i > 0 && id == 0 {
                return Err(HubError::Protocol(format!("getFeatureID({i}) が 0")));
            }
            if map.insert(id, i).is_some() {
                return Err(HubError::Protocol(format!(
                    "getFeatureID({i}) が重複: 0x{id:04X}"
                )));
            }
        }
        if map.len() != count as usize {
            return Err(HubError::Protocol(format!(
                "フィーチャーマップ件数不一致: {} != {count}",
                map.len()
            )));
        }
        if map.get(&F_ROOT) != Some(&0) || map.get(&F_FEATURE_SET) != Some(&fs_idx) {
            return Err(HubError::Protocol(
                "FEATURE_SET/ROOT のインデックスが不正".into(),
            ));
        }
        // 全件を ROOT getFeature で照合してからキャッシュする (遅延応答で
        // ずれた表をそのまま使い続けない)。
        for (&id, &idx) in &map {
            let r = self.request(0, 0, &id.to_be_bytes())?;
            if r.first().copied() != Some(idx) {
                return Err(HubError::Protocol(format!(
                    "feature 0x{id:04X} のインデックス検証失敗: expected {idx}, got {:?}",
                    r.first().copied()
                )));
            }
        }
        Ok(map)
    }

    pub fn has(&self, feature: u16) -> bool {
        self.feature_map()
            .map(|m| m.contains_key(&feature))
            .unwrap_or(false)
    }

    /// キャッシュ済みフィーチャー表だけを見る index 引き (実機に聞かない)。
    /// 睡眠中に開いてリスナー生成時に index が引けなかった場合でも、
    /// 後から表が引けた時点で通知照合に使えるようにするため。
    fn cached_feature_idx(&self, feature: u16) -> Option<u8> {
        self.features
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .and_then(|m| m.get(&feature).copied())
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
        match self.request_ctx(idx, function, params, Some(feature)) {
            Ok(r) => Ok(r),
            Err(e) => {
                if matches!(e, HubError::Protocol(_)) {
                    self.verify_or_invalidate_feature(feature, idx);
                }
                Err(e)
            }
        }
    }

    /// HID++ エラー応答後の自己修復。ROOT getFeature でキャッシュした
    /// インデックスを確かめ、ずれている (0/別インデックス/照合失敗) ときだけ
    /// 表を無効化する。正当な引数・機能エラーでは列挙し直さない。
    fn verify_or_invalidate_feature(&self, feature: u16, cached_idx: u8) {
        let confirmed = matches!(
            self.request(0, 0, &feature.to_be_bytes()),
            Ok(r) if r.first().copied() == Some(cached_idx)
        );
        if !confirmed {
            self.invalidate_feature_map();
        }
    }

    /// 応答を待たない送信 (Easy-Switch 切替のようにデバイスが離脱する要求用)。
    pub fn send_only(&self, feature_idx: u8, function: u8, params: &[u8]) -> HubResult<()> {
        let _guard = self.req_lock.lock().unwrap_or_else(|p| p.into_inner());
        let func_byte = (function << 4) | SW_ID;
        let mut body = vec![self.slot, feature_idx, func_byte];
        body.extend_from_slice(params);
        body.resize(19, 0);
        self.ch.send_report(0x11, &body)
    }

    /// フィーチャー ID 指定の要求 (書き込み系用)。無応答 (Disconnected) の
    /// ときだけ最大 3 回まで送り直す。レシーバーの混雑や通知の割り込みで
    /// 応答を 1 回取りこぼしても書き込みが即失敗しないようにするため。
    /// プロトコルエラー等の恒常的な失敗はそのまま返す。
    pub fn call_retry(&self, feature: u16, function: u8, params: &[u8]) -> HubResult<Vec<u8>> {
        let idx = self.idx(feature)?;
        let mut attempt = 0;
        loop {
            match self.request_ctx(idx, function, params, Some(feature)) {
                Err(HubError::Disconnected) if attempt < 2 => {
                    attempt += 1;
                    std::thread::sleep(std::time::Duration::from_millis(60));
                }
                Err(e) => {
                    if matches!(e, HubError::Protocol(_)) {
                        self.verify_or_invalidate_feature(feature, idx);
                    }
                    return Err(e);
                }
                Ok(r) => return Ok(r),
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
    ///
    /// divert 以外に persist (bit2) / rawXY (bit4) も valid ビット付きで
    /// 落とす。これら非対応の機種が valid ビットをエラーで拒否した場合は、
    /// その試行で 1 回だけ従来の divert のみの形式へフォールバックする。
    pub fn set_control_task_and_divert(&self, cid: u16, tid: u16, divert: bool) -> HubResult<()> {
        // 書き込み後に読み戻し、割り当て先とフラグが意図どおりに
        // なったか確かめる。一致しなければ書き直す (最大3回)。
        // 実機 (MX Ergo, 2026-11-30): キー割り当てを既定に戻しても
        // divert 解除がその場では効かず、アプリ再起動まで戻らなかった。
        for _ in 0..3 {
            let flags = self.current_flags(cid)?;
            let used_legacy =
                match self.set_control_reporting(cid, divert_flags(flags, divert), tid) {
                    Ok(()) => false,
                    Err(HubError::Protocol(_)) => {
                        self.set_control_reporting(cid, divert_flags_legacy(flags, divert), tid)?;
                        true
                    }
                    Err(e) => return Err(e),
                };
            let (got_flags, got_tid) = self.control_reporting(cid)?;
            let flags_ok = if used_legacy {
                (got_flags & 0x01 != 0) == divert
            } else {
                (got_flags & 0x01 != 0) == divert && (got_flags & 0x14 == 0)
            };
            if got_tid == tid && flags_ok {
                return Ok(());
            }
        }
        Err(HubError::Protocol(
            "割り当ての読み戻しが一致しない".into(),
        ))
    }

    // ---------------------------------------------------------- 0x1C00 永続割り当て

    /// PERSISTENT REMAPPABLE ACTION (0x1C00): 対応アクションビット (fn0, BE u16)。
    pub fn persistent_caps(&self) -> HubResult<u16> {
        let r = self.call(F_PERSISTENT_REMAPPABLE, 0, &[])?;
        if r.len() < 2 {
            return Err(HubError::Protocol("永続割り当て caps 応答が短い".into()));
        }
        Ok(u16::from_be_bytes([r[0], r[1]]))
    }

    /// 0x1C00 fn1: (コントロール数, ホスト数)。
    pub fn persistent_info(&self) -> HubResult<(u8, u8)> {
        let r = self.call(F_PERSISTENT_REMAPPABLE, 1, &[])?;
        if r.len() < 2 {
            return Err(HubError::Protocol("永続割り当て info 応答が短い".into()));
        }
        Ok((r[0], r[1]))
    }

    /// 0x1C00 fn2: 全コントロールの CID 一覧 (host 0xFF)。
    pub fn persistent_cids(&self) -> HubResult<Vec<u16>> {
        let (count, _) = self.persistent_info()?;
        let mut out = Vec::new();
        for i in 0..count.min(64) {
            let r = self.call(F_PERSISTENT_REMAPPABLE, 2, &[i, 0xFF])?;
            if r.len() < 2 {
                continue;
            }
            out.push(u16::from_be_bytes([r[0], r[1]]));
        }
        Ok(out)
    }

    /// 0x1C00 fn3: 永続割り当ての読み取り。CID/host エコーを検証し、不一致は最大 3 回リトライする。
    pub fn persistent_action(&self, cid: u16, host: u8) -> HubResult<PersistAction> {
        let cb = cid.to_be_bytes();
        for _ in 0..3 {
            let r = self.call(F_PERSISTENT_REMAPPABLE, 3, &[cb[0], cb[1], host])?;
            if r.len() < 8 {
                return Err(HubError::Protocol("永続割り当ての応答が短い".into()));
            }
            let got_cid = u16::from_be_bytes([r[0], r[1]]);
            let got_host = r[2];
            if got_cid == cid && (host == 0xFF || got_host == host) {
                return Ok(PersistAction {
                    host: got_host,
                    action: r[3],
                    value: u16::from_be_bytes([r[4], r[5]]),
                    modifier: r[6],
                    status: r[7],
                });
            }
        }
        Err(HubError::Protocol(
            "永続割り当ての CID/host エコーが一致しない".into(),
        ))
    }

    /// 0x1C00 fn4: 永続割り当ての書き込み。
    pub fn set_persistent_action(
        &self,
        cid: u16,
        host: u8,
        action: u8,
        value: u16,
        modifier: u8,
    ) -> HubResult<()> {
        let cb = cid.to_be_bytes();
        let vb = value.to_be_bytes();
        self.call_retry(
            F_PERSISTENT_REMAPPABLE,
            4,
            &[cb[0], cb[1], host, action, vb[0], vb[1], modifier],
        )?;
        Ok(())
    }

    /// 0x1C00 fn5: 永続割り当てを 1 件既定値へ戻す (fn6 工場リセットは使わない)。
    pub fn reset_persistent_action(&self, cid: u16, host: u8) -> HubResult<()> {
        let cb = cid.to_be_bytes();
        self.call_retry(F_PERSISTENT_REMAPPABLE, 5, &[cb[0], cb[1], host])?;
        Ok(())
    }

    // ---------------------------------------------------------- 0x4521 キー無効化

    /// DISABLE KEYS (0x4521): 対応ビットマスク (fn0)。
    pub fn disable_keys_supported(&self) -> HubResult<u8> {
        let r = self.call(F_DISABLE_KEYS, 0, &[])?;
        r.first()
            .copied()
            .ok_or_else(|| HubError::Protocol("キー無効化 caps 応答が空".into()))
    }

    /// 0x4521 fn1: 現在の無効化ビットマスク。
    pub fn disable_keys(&self) -> HubResult<u8> {
        let r = self.call(F_DISABLE_KEYS, 1, &[])?;
        r.first()
            .copied()
            .ok_or_else(|| HubError::Protocol("キー無効化応答が空".into()))
    }

    fn disable_keys_retry(&self) -> HubResult<u8> {
        let r = self.call_retry(F_DISABLE_KEYS, 1, &[])?;
        r.first()
            .copied()
            .ok_or_else(|| HubError::Protocol("キー無効化応答が空".into()))
    }

    /// 0x4521 fn2: 無効化ビットマスクを設定する (応答 byte0 を返す)。
    pub fn set_disable_keys(&self, mask: u8) -> HubResult<u8> {
        let r = self.call_retry(F_DISABLE_KEYS, 2, &[mask])?;
        r.first()
            .copied()
            .ok_or_else(|| HubError::Protocol("キー無効化設定応答が空".into()))
    }

    // ---------------------------------------------------------- 0x4220 ロックキー状態

    /// LOCK KEY STATE (0x4220) fn0: 現在のロックキー状態 (bit0 Num, bit1 Caps, bit2 Scroll)。
    pub fn lock_keys(&self) -> HubResult<LockKeys> {
        let r = self.call(F_LOCK_KEY_STATE, 0, &[])?;
        let bits = r
            .first()
            .copied()
            .ok_or_else(|| HubError::Protocol("ロックキー応答が空".into()))?;
        Ok(LockKeys::from_bits(bits))
    }

    // ---------------------------------------------------------- 0x1814 / 0x1815 Easy-Switch

    /// CHANGE HOST (0x1814) fn0: (ホスト数, 現在のホスト)。
    pub fn host_info(&self) -> HubResult<(u8, u8)> {
        let r = self.call(F_CHANGE_HOST, 0, &[])?;
        if r.len() < 2 {
            return Err(HubError::Protocol("ホスト情報応答が短い".into()));
        }
        Ok((r[0], r[1]))
    }

    /// HOSTS INFO (0x1815) fn1: 指定スロットがペアリング済みか。
    /// 名前が入っている場合もペアリング済みとして扱う (status=0 でも名前が残る機種がある)。
    /// 明示的に status=0 かつ name_len=0 のときだけ Ok(false) (未接続)。
    pub fn host_slot_paired(&self, host: u8) -> HubResult<bool> {
        for _ in 0..3 {
            let r = self.call(F_HOSTS_INFO, 1, &[host])?;
            if r.len() < 5 {
                return Err(HubError::Protocol("ホスト状態応答が短い".into()));
            }
            if r[0] != host {
                continue;
            }
            let status = r[1];
            let name_len = r[4];
            if status == 1 || name_len > 0 {
                return Ok(true);
            }
            if status == 0 && name_len == 0 {
                return Ok(false);
            }
            return Err(HubError::Protocol(format!(
                "不明なホスト状態: status={status}, name_len={name_len}"
            )));
        }
        Err(HubError::Protocol(
            "ホスト状態の host エコーが一致しない".into(),
        ))
    }

    /// HOSTS INFO (0x1815) fn1/fn3: 指定スロットのホスト名 (14B 分割)。失敗・空は None。
    pub fn host_name(&self, host: u8) -> Option<String> {
        let info = self.call(F_HOSTS_INFO, 1, &[host]).ok()?;
        if info.len() < 5 || info[0] != host {
            return None;
        }
        let total = info[4] as usize;
        if total == 0 {
            return None;
        }
        let mut bytes = Vec::with_capacity(total.min(128));
        let mut offset = 0usize;
        while offset < total && offset < 128 {
            let chunk = self.call(F_HOSTS_INFO, 3, &[host, offset as u8]).ok()?;
            if chunk.len() < 3 || chunk[0] != host {
                return None;
            }
            let data = &chunk[2..];
            let take = data.len().min(total - offset);
            if take == 0 {
                break;
            }
            bytes.extend_from_slice(&data[..take]);
            offset += take;
        }
        while bytes.last() == Some(&0) {
            bytes.pop();
        }
        let name = String::from_utf8_lossy(&bytes)
            .trim_matches(char::from(0))
            .trim()
            .to_string();
        (!name.is_empty()).then_some(name)
    }

    /// CHANGE HOST (0x1814) fn1: 切替送信のみ (デバイスは離脱するため応答待ちしない)。
    pub fn send_switch_host(&self, host: u8) -> HubResult<()> {
        let idx = self.idx(F_CHANGE_HOST)?;
        self.send_only(idx, 1, &[host])
    }

    /// ガード付き接続先切替。範囲外・未ペアリング・状態確認失敗では絶対に送信しない。
    pub fn switch_host_guarded(&self, target: u8) -> HubResult<()> {
        let (count, current) = self.host_info()?;
        if target >= count {
            return Err(HubError::Invalid(format!(
                "接続先{}は範囲外です (台数 {count})",
                target as usize + 1
            )));
        }
        if target == current {
            return Ok(());
        }
        if self.has(F_HOSTS_INFO) {
            match self.host_slot_paired(target) {
                Ok(true) => {}
                Ok(false) => {
                    return Err(HubError::Invalid(format!(
                        "接続先{}は未接続のため切り替えられません",
                        target as usize + 1
                    )));
                }
                Err(e) => return Err(e),
            }
        }
        self.send_switch_host(target)
    }
}

/// 0x1C00 fn3 の永続割り当て 1 件。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PersistAction {
    /// fn3 応答の host バイト (host=0xFF 指定時は解決済みの現在 host)。
    pub host: u8,
    pub action: u8,
    pub value: u16,
    pub modifier: u8,
    pub status: u8,
}

/// 0x1C00 のキャッシュ。
#[derive(Clone, Debug)]
struct PersistState {
    caps: u16,
    host_count: u8,
    cids: Vec<u16>,
    actions: BTreeMap<u16, PersistAction>,
}

/// 0x1814 / 0x1815 のキャッシュ。
#[derive(Clone, Debug)]
struct HostState {
    host_count: u8,
    /// 各スロット (0..host_count) の (ペアリング名, 明示的に未接続か)。
    slots: Vec<(Option<String>, bool)>,
}

/// 0x4521 の対応キー定義 (bit, setting id, 表示名)。
const DISABLE_KEY_SPECS: &[(u8, &str, &str)] = &[
    (0x01, "disable_caps", "Caps Lock を無効化"),
    (0x02, "disable_num", "Num Lock を無効化"),
    (0x04, "disable_scroll", "Scroll Lock を無効化"),
    (0x08, "disable_insert", "Insert を無効化"),
    (0x10, "disable_win", "Win キーを無効化"),
];

fn disable_key_bit(id: &str) -> Option<u8> {
    DISABLE_KEY_SPECS
        .iter()
        .find(|(_, sid, _)| *sid == id)
        .map(|(bit, _, _)| *bit)
}

fn apply_disable_bit(current: u8, bit: u8, on: bool) -> u8 {
    if on {
        current | bit
    } else {
        current & !bit
    }
}

/// MX Ergo (0x1C00) の既定割り当て (CID → (action, value))。実機実測
/// (brief-045.md)。fn5 リセット後の「既定」状態 (status bit0 = 0) では
/// ファーム内部ラッチが壊れて戻るボタンが無反応になることがあり
/// (2026-12-22 実機確認)、既定値を fn4 で明示書き込みすると直る。
/// 明示書き込み後は status bit0 = 1 になるため、表示・検証では
/// この表と一致するものを「既定」として扱う。
fn persist_default(cid: u16) -> Option<(u8, u16)> {
    Some(match cid {
        0x0050 => (2, 0x0001),
        0x0051 => (2, 0x0002),
        0x0052 => (2, 0x0004),
        0x0053 => (2, 0x0008),
        0x0056 => (2, 0x0010),
        0x00ED => (2, 0x2000),
        0x005B => (6, 0x4000),
        0x005D => (6, 0x8000),
        _ => return None,
    })
}

fn persist_is_default(cid: u16, action: u8, value: u16) -> bool {
    persist_default(cid) == Some((action, value))
}

/// 永続割り当ての読み取り値 → 選択肢の値 (i64)。
/// status bit0 が 0 なら既定 (0)。status bit0 = 1 でも (action, value) が
/// 既定表と一致すれば明示既定として 0。action == 0 なら無効 (-1)、
/// それ以外は (action << 16) | value。
fn persist_encode(cid: u16, action: u8, value: u16, status: u8) -> i64 {
    if status & 0x01 == 0 || persist_is_default(cid, action, value) {
        0
    } else if action == 0 {
        -1
    } else {
        ((action as i64) << 16) | (value as i64)
    }
}

/// 永続割り当ての選択肢の値 (i64) → 書き込み内容 (None = fn5 リセット後に既定値を明示書き込み、Some((action, value)) = fn4)。
fn persist_decode(choice: i64) -> HubResult<Option<(u8, u16)>> {
    if choice == 0 {
        return Ok(None);
    }
    if choice == -1 {
        return Ok(Some((0, 0)));
    }
    if choice < 0 || choice > 0x00FF_FFFF {
        return Err(HubError::Invalid(format!(
            "永続割り当ての値が不正です: {choice}"
        )));
    }
    let action = ((choice >> 16) & 0xFF) as u8;
    let value = (choice & 0xFFFF) as u16;
    if action > 9 || (action == 0 && value != 0) {
        return Err(HubError::Invalid(format!(
            "永続割り当てのアクションが不正です: action={action}, value={value:04X}"
        )));
    }
    Ok(Some((action, value)))
}

/// 0x1C00 caps ビットに対するアクション種別の許可判定。
fn persist_action_allowed(caps: u16, action: u8) -> bool {
    match action {
        0 => true,
        1..=9 => (caps & (1u16 << (action - 1))) != 0,
        _ => false,
    }
}

/// 書き込み後の fn3 読み戻しが選択値と一致するか。
/// choice = 0 (既定) は status bit0 = 0、または既定値を明示書き込み済み
/// (status bit0 = 1 だが (action, value) が既定表と一致) のどちらでも真。
fn persist_matches(cid: u16, choice: i64, got: &PersistAction) -> bool {
    if choice == 0 {
        got.status & 0x01 == 0 || persist_is_default(cid, got.action, got.value)
    } else if choice == -1 {
        got.action == 0
    } else {
        let action = ((choice >> 16) & 0xFF) as u8;
        let value = (choice & 0xFFFF) as u16;
        got.action == action && got.value == value
    }
}

/// 自動修復の判定: status bit0 = 0 (未リマップ = 既定) で action がある
/// ものだけ。status bit0 = 1 (明示書き込み済み/カスタム) と
/// action == 0 (空) は書かない。
fn persist_needs_explicit_repair(a: &PersistAction) -> bool {
    a.status & 0x01 == 0 && a.action != 0
}

/// マウスの永続割り当てが「既定」状態なら、同じ action/value/modifier を
/// 現在 host へ fn4 で明示書き込みして内部ラッチを直す (2026-12-22 実機:
/// fn5 リセット後の既定状態で戻るボタンが無反応になり、明示書き込みで
/// 復旧。読み戻しには異常が現れない)。書き込み後は status bit0 = 1 に
/// なるため cid/host ごとに実質 1 回だけ。失敗は非致命で元の値を返す。
fn repair_persist_if_default(session: &Session, cid: u16, a: PersistAction) -> PersistAction {
    if !persist_needs_explicit_repair(&a) || a.host == 0xFF {
        return a;
    }
    if session
        .set_persistent_action(cid, a.host, a.action, a.value, a.modifier)
        .is_err()
    {
        return a;
    }
    session.persistent_action(cid, a.host).unwrap_or(a)
}

/// 永続割り当ての適用 (全 host、読み戻し検証つき、最大 3 回)。
/// choice = 0 (既定) は fn5 リセットだけで終わらせず、各 host で
/// fn5 → fn3 で既定値を読む → 同じ値を fn4 で明示書き込む。fn5 直後の
/// 既定状態のままにすると内部ラッチが壊れてボタンが無反応になることが
/// あるため (2026-12-22 実機確認)。既定が空 (action == 0) の場合は
/// 明示書き込みすると無効化になってしまうので書かない。
fn apply_persist_choice(
    session: &Session,
    cid: u16,
    targets: &[u8],
    choice: i64,
    decoded: Option<(u8, u16)>,
) -> HubResult<PersistAction> {
    for _ in 0..3 {
        for &h in targets {
            match decoded {
                None => {
                    session.reset_persistent_action(cid, h)?;
                    let def = session.persistent_action(cid, h)?;
                    if def.action != 0 {
                        session.set_persistent_action(
                            cid,
                            def.host,
                            def.action,
                            def.value,
                            def.modifier,
                        )?;
                    }
                }
                Some((action, val)) => {
                    session.set_persistent_action(cid, h, action, val, 0)?;
                }
            }
        }
        let got = session.persistent_action(cid, 0xFF)?;
        if persist_matches(cid, choice, &got) {
            return Ok(got);
        }
    }
    Err(HubError::Protocol(
        "永続割り当ての読み戻しが一致しない".into(),
    ))
}

/// 0x1C00 の初期読み。マウスでは既定状態のものを明示書き込みで修復する。
/// 非対応・取得失敗は None (open/read を落とさない)。
fn load_persist_state(session: &Session, is_mouse: bool) -> Option<PersistState> {
    if !session.has(F_PERSISTENT_REMAPPABLE) {
        return None;
    }
    let (Ok(caps), Ok((_count, host_count)), Ok(cids)) = (
        session.persistent_caps(),
        session.persistent_info(),
        session.persistent_cids(),
    ) else {
        return None;
    };
    if cids.is_empty() {
        return None;
    }
    let mut actions = BTreeMap::new();
    for &cid in &cids {
        if let Ok(a) = session.persistent_action(cid, 0xFF) {
            let a = if is_mouse {
                repair_persist_if_default(session, cid, a)
            } else {
                a
            };
            actions.insert(cid, a);
        }
    }
    Some(PersistState {
        caps,
        host_count,
        cids,
        actions,
    })
}

/// 永続割り当てのキーボード選択肢 (HID usage page 7)。
fn persist_keyboard_options() -> Vec<ChoiceOpt> {
    let mut out = Vec::new();
    let push = |out: &mut Vec<ChoiceOpt>, usage: u16, name: &str| {
        out.push(ChoiceOpt::new(
            (1i64 << 16) | (usage as i64),
            format!("キー: {name}"),
        ));
    };
    for usage in 0x04u16..=0x1D {
        let ch = (b'A' + (usage - 0x04) as u8) as char;
        push(&mut out, usage, &ch.to_string());
    }
    for usage in 0x1Eu16..=0x26 {
        let ch = (b'1' + (usage - 0x1E) as u8) as char;
        push(&mut out, usage, &ch.to_string());
    }
    for &(usage, name) in &[
        (0x27u16, "0"),
        (0x28, "Enter"),
        (0x29, "Esc"),
        (0x2A, "Backspace"),
        (0x2B, "Tab"),
        (0x2C, "Space"),
        (0x2D, "-"),
        (0x2E, "="),
        (0x2F, "["),
        (0x30, "]"),
        (0x31, "\\"),
        (0x33, ";"),
        (0x34, "'"),
        (0x35, "`"),
        (0x36, ","),
        (0x37, "."),
        (0x38, "/"),
        (0x39, "Caps Lock"),
    ] {
        push(&mut out, usage, name);
    }
    for i in 0..12u16 {
        push(&mut out, 0x3A + i, &format!("F{}", i + 1));
    }
    for &(usage, name) in &[
        (0x46u16, "PrintScreen"),
        (0x47, "Scroll Lock"),
        (0x48, "Pause"),
        (0x49, "Insert"),
        (0x4A, "Home"),
        (0x4B, "PageUp"),
        (0x4C, "Delete"),
        (0x4D, "End"),
        (0x4E, "PageDown"),
        (0x4F, "Right"),
        (0x50, "Left"),
        (0x51, "Down"),
        (0x52, "Up"),
        (0x53, "NumLock"),
        (0x54, "テンキー /"),
        (0x55, "テンキー *"),
        (0x56, "テンキー -"),
        (0x57, "テンキー +"),
        (0x58, "Enter(テンキー)"),
    ] {
        push(&mut out, usage, name);
    }
    for i in 0..9u16 {
        push(&mut out, 0x59 + i, &format!("テンキー{}", i + 1));
    }
    for &(usage, name) in &[
        (0x62u16, "テンキー0"),
        (0x63, "テンキー."),
        (0xE0, "左Ctrl"),
        (0xE1, "左Shift"),
        (0xE2, "左Alt"),
        (0xE3, "左Win"),
        (0xE4, "右Ctrl"),
        (0xE5, "右Shift"),
        (0xE6, "右Alt"),
        (0xE7, "右Win"),
    ] {
        push(&mut out, usage, name);
    }
    out
}

/// 0x1C00 caps と現在値から UI 用の選択肢一覧を作る。
fn persist_options_for(caps: u16, cid: u16, current: Option<&PersistAction>) -> Vec<ChoiceOpt> {
    let mut opts = vec![ChoiceOpt::new(0, "既定"), ChoiceOpt::new(-1, "無効")];
    if caps & (1 << 1) != 0 {
        for (mask, name) in [
            (0x0001u16, "左ボタン"),
            (0x0002, "右ボタン"),
            (0x0004, "中ボタン"),
            (0x0008, "戻るボタン"),
            (0x0010, "進むボタン"),
            (0x2000, "DPI切替ボタン"),
        ] {
            opts.push(ChoiceOpt::new(
                (2i64 << 16) | (mask as i64),
                format!("マウス: {name}"),
            ));
        }
    }
    if caps & (1 << 5) != 0 {
        opts.push(ChoiceOpt::new((6i64 << 16) | 0x4000, "横スクロール左"));
        opts.push(ChoiceOpt::new((6i64 << 16) | 0x8000, "横スクロール右"));
    }
    if caps & (1 << 0) != 0 {
        opts.extend(persist_keyboard_options());
    }
    if let Some(cur) = current.filter(|a| a.status & 0x01 != 0) {
        let enc = persist_encode(cid, cur.action, cur.value, cur.status);
        // 明示既定 (enc = 0) は「既定」選択肢で表せるので現在ラベルを足さない。
        if enc != 0 {
            let label = format!(
                "現在 (action {} / value {:04X} / 修飾 {:02X})",
                cur.action, cur.value, cur.modifier
            );
            if cur.modifier != 0 {
                if let Some(existing) = opts.iter_mut().find(|o| o.value == enc) {
                    existing.label = label;
                } else {
                    opts.push(ChoiceOpt::new(enc, label));
                }
            } else if !opts.iter().any(|o| o.value == enc) {
                opts.push(ChoiceOpt::new(enc, label));
            }
        }
    }
    opts
}

/// fn3 のフラグバイトにおける divert / persist / rawXY の読み替え。
/// 仕様 (0x1B04 setCidReporting):
///   bit0 divert, bit1 dvalid, bit2 persist, bit3 pvalid,
///   bit4 rawXY, bit5 rvalid。
/// persist と rawXY は常に 0 に落としつつ valid ビットも立て、
/// 上位 2 ビット (bit6-7) だけを現在値から保つ。
/// - `divert=true`  -> `(current & 0xC0) | 0x2B`
/// - `divert=false` -> `(current & 0xC0) | 0x2A`
fn divert_flags(current: u8, divert: bool) -> u8 {
    let base = current & 0xC0;
    if divert {
        base | 0x2B
    } else {
        base | 0x2A
    }
}

/// 従来形式の fn3 フラグ読み替え (divert と dvalid のみ触る)。
/// pvalid/rvalid を拒否する機種へのフォールバック用。
fn divert_flags_legacy(current: u8, divert: bool) -> u8 {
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

    /// マウス系コントロールか。fn1 フラグ (raw[0]) の bit0 が根拠
    /// (公開仕様のフラグ定義)。
    pub fn is_mouse(&self) -> bool {
        self.raw.first().is_some_and(|f| f & 0x01 != 0)
    }
}

/// マウス判定: 種別が Mouse、またはいずれかのコントロールの mouse フラグ
/// (fn1 raw[0] bit0) が立っている。
fn is_mouse_device(kind: DeviceKind, controls: &[ReprogControl]) -> bool {
    kind == DeviceKind::Mouse || controls.iter().any(ReprogControl::is_mouse)
}

/// マウスのコントロールに対して正規化書き込み (divert/persist/rawXY 解除) を
/// 行うべきかと、書き込むタスク ID を返す純粋判定。
/// - キー割り当て中 (`key_assigned == true`) はホスト転送を維持するため `None`。
/// - 読み戻しが既定 (`tid == 0` または `tid == cid`) でも divert/persist/rawXY を確実に落とすため
///   `Some(cid)` を返す。
/// - 別のカスタム割り当て (`tid != 0 && tid != cid`) は壊さないよう `Some(tid)`。
fn mouse_normalize_target(cid: u16, _flags: u8, tid: u16, key_assigned: bool) -> Option<u16> {
    if key_assigned {
        None
    } else if tid == 0 || tid == cid {
        Some(cid)
    } else {
        Some(tid)
    }
}

/// controls キャッシュが空のときだけ `reprog_controls()` を 1 回だけ試行し、
/// 取得できたら共有キャッシュへ保存してスナップショットを返す。
fn refetch_controls_if_empty(
    session: &Session,
    controls: &Mutex<Vec<ReprogControl>>,
) -> Vec<ReprogControl> {
    let snap = controls.lock().unwrap_or_else(|p| p.into_inner()).clone();
    if !snap.is_empty() {
        return snap;
    }
    if let Ok(fetched) = session.reprog_controls() {
        if !fetched.is_empty() {
            *controls.lock().unwrap_or_else(|p| p.into_inner()) = fetched.clone();
        }
        return fetched;
    }
    snap
}

/// マウス系コントロールを正規化書き戻しする (キー割り当て中はスキップ)。
/// divert/persist/rawXY の残留を落とすためのもので、既定に見えても書く。
/// なお 2026-12-22 実機確認では、戻るボタン無反応はこの fn3 正規化では
/// 直らず、原因は 0x1C00 の fn5 リセット後の既定状態でファーム内部
/// ラッチが壊れることだった (永続割り当ての明示書き込みで復旧。
/// repair_persist_if_default 参照)。
fn normalize_mouse_controls(
    session: &Session,
    controls: &[ReprogControl],
    key_assign: &Mutex<HashMap<u16, i64>>,
) {
    let assigned = key_assign
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    for c in controls {
        let Ok((flags, tid)) = session.control_reporting(c.cid) else {
            continue;
        };
        if let Some(target_tid) =
            mouse_normalize_target(c.cid, flags, tid, assigned.contains_key(&c.cid))
        {
            let _ = session.set_control_task_and_divert(c.cid, target_tid, false);
        }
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

/// 追加通知のコールバック。
#[derive(Default)]
pub struct HidppCallbacks {
    pub on_lock_keys: Option<Arc<dyn Fn(LockKeys) + Send + Sync>>,
    pub on_host_switch: Option<Arc<dyn Fn(u8, u8) + Send + Sync>>,
}

pub struct HidppDriver {
    session: Arc<Session>,
    info: Arc<Mutex<DeviceInfo>>,
    /// 0x1B04 のコントロール一覧 (open 時に読む。無ければ空、起床/読み取り時に再取得)。
    controls: Arc<Mutex<Vec<ReprogControl>>>,
    /// 0x1C00 の永続割り当てキャッシュ (非対応・取得失敗は None)。
    persist: Mutex<Option<PersistState>>,
    /// 0x4521 の対応キービットマスク (非対応・取得失敗は None)。
    disable_keys_supported: Option<u8>,
    /// 0x4220 ロックキー状態があるか。
    has_lock_keys: bool,
    /// 0x4220 ロックキー状態のキャッシュ (リスナースレッドと共有)。
    lock_keys: Arc<Mutex<Option<LockKeys>>>,
    /// 0x1814 / 0x1815 の Easy-Switch キャッシュ (非対応・取得失敗は None)。
    hosts: Option<HostState>,
    /// マウスボタンへのキー割り当て (割り当て元 CID → 疑似タスク ID)。
    /// 割り当てたキーはファーム側に残らない情報なのでドライバが保持し、
    /// read() でファームの報告 (割り当て先 = 自分自身 + divert) と
    /// 突き合わせて返す。
    key_assign: Arc<Mutex<HashMap<u16, i64>>>,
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
    info: Arc<Mutex<DeviceInfo>>,
    controls: Arc<Mutex<Vec<ReprogControl>>>,
    key_assign: Arc<Mutex<HashMap<u16, i64>>>,
    /// 希望ポインタ速度 (適用で決まった値)。スリープ・接続先切替で
    /// デバイス側は既定に戻るため、起床通知の直後に開き直し・全読み直しを
    /// 待たず直接書き戻す。デバイスから読んだ揮発値で上書きしてはいけない
    /// (再接続直後の読みは既定値になっており、希望値が壊れる)。
    pointer_speed: Mutex<Option<f32>>,
    fn_pin: Arc<FnPin>,
    /// 即時復元の後に呼ぶ通知 (ストア側の非同期フルリロード用)。
    on_woke: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 直近の起床処理時刻 (0x41 と 0x1D4B の二重発火を 1 回に寄せる)。
    last_wake: Mutex<Option<std::time::Instant>>,
}

impl WakeShared {
    /// 適用された希望値を覚える (常に上書き)。
    fn remember_pointer_speed(&self, v: f32) {
        *self.pointer_speed.lock().unwrap_or_else(|p| p.into_inner()) = Some(v);
    }

    /// 読み取り値で希望値を初期化するのは未設定のときだけ。再接続直後の
    /// 読み (既定に戻った値) で希望値を壊さないため。
    fn remember_pointer_speed_if_unset(&self, v: f32) {
        let mut slot = self.pointer_speed.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_none() {
            *slot = Some(v);
        }
    }

    /// 起床通知 1 件分。保存済みの揮発性設定を直接書き戻し、マウスなら
    /// コントロールを正規化してから `on_woke` で知らせる (全読み直しは後段で非同期に)。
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
            if self.session.set_pointer_speed(v).is_err() {
                // 書き戻し失敗 (起床直後でまだ応答できない等) は握り潰さず、
                // デバウンスを解いて後続の起床通知 (0x41 の後の 0x1D4B 等) で
                // 再試行できるようにする。
                *self.last_wake.lock().unwrap_or_else(|p| p.into_inner()) = None;
            }
        }
        if self.fn_pin.enabled.load(Ordering::Relaxed) {
            // Fロック固定: 固定先へ書き戻す (set_fn_swap は新鮮な
            // 読み替え書きなので、起床で構造が変わっていても安全)。
            let _ = self
                .session
                .set_fn_swap(self.fn_pin.target.load(Ordering::Relaxed));
        }
        let kind = self.info.lock().unwrap_or_else(|p| p.into_inner()).kind;
        // キーボードは正規化対象外なので、controls の再取得もしない。
        // 種別不明 (Other) のときは mouse フラグで判定するため再取得する。
        if kind != DeviceKind::Keyboard {
            let controls = refetch_controls_if_empty(&self.session, &self.controls);
            if is_mouse_device(kind, &controls) {
                normalize_mouse_controls(&self.session, &controls, &self.key_assign);
            }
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

/// ロックキー状態通知フレームか (`0x4220` の function 0 通知、sw_id 0)。
fn lock_keys_frame(f: &[u8], slot: u8, lock_idx: Option<u8>) -> Option<LockKeys> {
    if f.len() >= 5 && f[0] == 0x11 && f[1] == slot && lock_idx == Some(f[2]) && f[3] == 0x00 {
        Some(LockKeys::from_bits(f[4]))
    } else {
        None
    }
}

/// ホスト切替要求通知フレームか (`0x1814` の function 0 通知、sw_id 0、from != to)。
fn host_switch_frame(f: &[u8], slot: u8, change_host_idx: Option<u8>) -> Option<(u8, u8)> {
    if f.len() >= 6
        && f[0] == 0x11
        && f[1] == slot
        && change_host_idx == Some(f[2])
        && f[3] == 0x00
        && f[4] != f[5]
    {
        Some((f[4], f[5]))
    } else {
        None
    }
}

/// 通知リスナーが扱う feature index と共有状態。
struct ListenerCfg {
    reprog_idx: Option<u8>,
    status_idx: Option<u8>,
    lock_idx: Option<u8>,
    change_host_idx: Option<u8>,
    lock_cache: Arc<Mutex<Option<LockKeys>>>,
    on_lock_keys: Option<Arc<dyn Fn(LockKeys) + Send + Sync>>,
    on_host_switch: Option<Arc<dyn Fn(u8, u8) + Send + Sync>>,
}

/// 通知の受信スレッド。要求用のハンドルとは別のハンドルで
/// 読む (Windows の HID 入力は全ハンドルへ配信されるため、要求の応答を
/// 奪わない。2026-11-20 の logidiv 実機確認でも、アプリ稼働中に別
/// ハンドルで通知が読めた)。
/// - 起床通知 (0x1D4B function 0 / レシーバー 0x41) は即時復元へ。
/// - 0x4220 function 0 通知 (ロックキー状態変化) はキャッシュ更新 + コールバック。
/// - 0x1814 function 0 通知 (ホスト切替要求) はコールバック。
/// - 0x1B04 の function 0 通知 (divertedButtonsEvent: 押下中 CID の
///   u16 リスト) は差分にして押下/解放イベントをキューへ積む。
/// short コレクション側は reprog/status/lock/change_host の index を None で渡し、
/// 0x41 だけを拾う。
fn divert_listener(
    dev: hidapi::HidDevice,
    slot: u8,
    mut cfg: ListenerCfg,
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
        // 睡眠中に開いて status index が引けていなかった場合、後から
        // キャッシュされたフィーチャー表で補う (0x1D4B を取りこぼさない)。
        if cfg.status_idx.is_none() && f[0] == 0x11 && f[3] == 0x00 {
            cfg.status_idx = wake.session.cached_feature_idx(F_WIRELESS_DEVICE_STATUS);
        }
        if is_wake_frame(f, slot, cfg.status_idx) {
            wake.handle_wake();
            continue;
        }
        if let Some(keys) = lock_keys_frame(f, slot, cfg.lock_idx) {
            let changed = {
                let mut cache = cfg.lock_cache.lock().unwrap_or_else(|p| p.into_inner());
                let prev_keys = *cache;
                *cache = Some(keys);
                prev_keys != Some(keys)
            };
            if changed {
                if let Some(cb) = &cfg.on_lock_keys {
                    cb(keys);
                }
            }
            continue;
        }
        if let Some((from, to)) = host_switch_frame(f, slot, cfg.change_host_idx) {
            if let Some(cb) = &cfg.on_host_switch {
                cb(from, to);
            }
            continue;
        }
        if !is_divert_frame(f, slot, cfg.reprog_idx) {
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
    callbacks: HidppCallbacks,
) -> HubResult<HidppDriver> {
    // HID++ long レポートは report ID 込みで 20B (他のドライバの 65B と同じ数え方)。
    let ch = Arc::new(Channel::open(dev, 20, 20));
    let session = Arc::new(Session::new(ch, slot));
    let fn_pin = Arc::new(FnPin {
        enabled: AtomicBool::new(false),
        target: AtomicBool::new(false),
    });
    let info_shared = Arc::new(Mutex::new(info));
    let controls_shared = Arc::new(Mutex::new(Vec::new()));
    let key_assign_shared = Arc::new(Mutex::new(HashMap::new()));
    let wake = Arc::new(WakeShared {
        session: session.clone(),
        info: info_shared.clone(),
        controls: controls_shared.clone(),
        key_assign: key_assign_shared.clone(),
        pointer_speed: Mutex::new(None),
        fn_pin: fn_pin.clone(),
        on_woke,
        last_wake: Mutex::new(None),
    });
    let mut drv = HidppDriver {
        session,
        info: info_shared,
        controls: controls_shared,
        persist: Mutex::new(None),
        disable_keys_supported: None,
        has_lock_keys: false,
        lock_keys: Arc::new(Mutex::new(None)),
        hosts: None,
        key_assign: key_assign_shared,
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
        if is_mouse_device(kind, &controls) {
            // open 直後はキー割り当ての記憶 (key_assign) が空なので、全コントロールを
            // 正規化書き戻しする (divert/persist/rawXY 解除)。
            // キー割り当てが前回状態復元/自動化で必要な場合は、読み込み後の差分適用で
            // 再設定される。
            normalize_mouse_controls(&drv.session, &controls, &drv.key_assign);
        }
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
        *drv.controls.lock().unwrap_or_else(|p| p.into_inner()) = controls;
    }
    // 0x1C00: 永続割り当ての初期読み (失敗しても open は落とさない)。
    // マウスでは既定状態のものを明示書き込みで修復する (戻る無反応対策)。
    {
        let kind = drv.info.lock().unwrap_or_else(|p| p.into_inner()).kind;
        let controls = drv
            .controls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let is_mouse = is_mouse_device(kind, &controls);
        if let Some(ps) = load_persist_state(&drv.session, is_mouse) {
            *drv.persist.lock().unwrap_or_else(|p| p.into_inner()) = Some(ps);
        }
    }
    // 0x4521: キー無効化の対応マスクをキャッシュ。
    if drv.session.has(F_DISABLE_KEYS) {
        drv.disable_keys_supported = drv.session.disable_keys_supported().ok();
    }
    // 0x4220: ロックキー状態の初期読み。
    drv.has_lock_keys = drv.session.has(F_LOCK_KEY_STATE);
    let initial_lock_keys = if drv.has_lock_keys {
        drv.session.lock_keys().ok()
    } else {
        None
    };
    if let Some(lk) = initial_lock_keys {
        *drv.lock_keys.lock().unwrap_or_else(|p| p.into_inner()) = Some(lk);
    }
    // 0x1814 / 0x1815: Easy-Switch のホスト数と名前をキャッシュ (0x1814 の台数を信頼)。
    if drv.session.has(F_CHANGE_HOST) {
        if let Ok((host_count, _current)) = drv.session.host_info() {
            if host_count > 0 {
                let has_info = drv.session.has(F_HOSTS_INFO);
                let mut slots = Vec::with_capacity(host_count as usize);
                for h in 0..host_count {
                    if has_info {
                        let name = drv.session.host_name(h);
                        let empty = matches!(drv.session.host_slot_paired(h), Ok(false));
                        slots.push((name, empty));
                    } else {
                        slots.push((None, false));
                    }
                }
                drv.hosts = Some(HostState { host_count, slots });
            }
        }
    }
    // 通知リスナーを張る。divert イベント (割り当て先の動作はホスト側が
    // 実行する。キーボードの特殊キーとマウスボタンのキー割り当てが対象) と
    // 起床通知 (0x1D4B / 0x41)・ロックキー通知 (0x4220)・ホスト切替通知
    // (0x1814) を拾う。controls が空でも、睡眠中に開いて feature index が
    // 引けなくても張る — 0x41 は index 不要で、起床後の書き戻しはその時点で
    // feature 表を引き直して行える。
    // リスナー用ハンドルが無い場合は通知が届かないだけで、起床検知は
    // ポーリング (保険) に落ちる。
    let kind = drv.info.lock().unwrap_or_else(|p| p.into_inner()).kind;
    let (reprog_idx, status_idx, lock_idx, change_host_idx) = match drv.session.feature_map() {
        Ok(map) => (
            map.get(&F_REPROG_CONTROLS_V4).copied(),
            map.get(&F_WIRELESS_DEVICE_STATUS).copied(),
            map.get(&F_LOCK_KEY_STATE).copied(),
            map.get(&F_CHANGE_HOST).copied(),
        ),
        Err(_) => (None, None, None, None),
    };
    let on_lock_init = callbacks.on_lock_keys.clone();
    if let Some(ldev) = listener_dev {
        let events = drv.events.clone();
        let stop = drv.listener_stop.clone();
        let wake = drv.wake.clone();
        let cfg = ListenerCfg {
            reprog_idx,
            status_idx,
            lock_idx,
            change_host_idx,
            lock_cache: drv.lock_keys.clone(),
            on_lock_keys: callbacks.on_lock_keys,
            on_host_switch: callbacks.on_host_switch,
        };
        drv.listener = Some(std::thread::spawn(move || {
            divert_listener(ldev, slot, cfg, events, wake, stop)
        }));
    }
    if let Some(sdev) = short_listener_dev {
        // short コレクション (usage 1) は 0x41 専用。その他は long 側で拾う。
        let events = drv.events.clone();
        let stop = drv.listener_stop.clone();
        let wake = drv.wake.clone();
        let cfg = ListenerCfg {
            reprog_idx: None,
            status_idx: None,
            lock_idx: None,
            change_host_idx: None,
            lock_cache: drv.lock_keys.clone(),
            on_lock_keys: None,
            on_host_switch: None,
        };
        drv.short_listener = Some(std::thread::spawn(move || {
            divert_listener(sdev, slot, cfg, events, wake, stop)
        }));
    }
    // 初期のロックキー状態を通知しておく (最初の変化を待たずにトレイへ出す)。
    if let (Some(lk), Some(cb)) = (initial_lock_keys, on_lock_init) {
        cb(lk);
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
/// 「無効」(-1) は、割り当て先が自分自身で divert (bit0) / persist (bit2) /
/// rawXY (bit4) のいずれかが立っている状態 (押下がホストへ転送され、ホストが
/// 何もしない = キーが効かない)。無効にできるのはキーボードの divert 可能な
/// キーだけなので、呼び出し側が `can_disable` でそれを伝える。
fn choice_for_reporting(cid: u16, flags: u8, tid: u16, can_disable: bool) -> i64 {
    if can_disable && tid == cid && flags & 0x15 != 0 {
        -1
    } else {
        choice_for_task(cid, tid)
    }
}

impl HidppDriver {
    fn is_mouse(&self, controls: &[ReprogControl]) -> bool {
        let kind = self.info.lock().unwrap_or_else(|p| p.into_inner()).kind;
        is_mouse_device(kind, controls)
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
        caps.lock_keys = self.has_lock_keys;
        let kind = self.info.lock().unwrap_or_else(|p| p.into_inner()).kind;
        if self.session.fn_feature().is_some() {
            let mut s = SettingSpec::toggle("fn_swap", section::KEYBOARD, "Fnキー切替");
            s.help = Some("ON で F1〜F12 を Fn なしで使います (メディアキーは Fn 同時押し)".into());
            caps.settings.push(s);
            // Fロック固定はキーボード専用 (Fロックキー自体がキーボードのキー)。
            if kind == DeviceKind::Keyboard {
                let mut p = SettingSpec::toggle("fn_lock_pin", section::KEYBOARD, "Fロック固定");
                p.help = Some(
                    "ON の間、Fロックキーで Fn 切替が変わっても自動で元に戻します (このアプリが起動している間だけ)"
                        .into(),
                );
                caps.settings.push(p);
            }
        }
        // 0x4521: キー無効化 (対応ビットのみ)。
        if let Some(sup) = self.disable_keys_supported {
            for &(bit, id, label) in DISABLE_KEY_SPECS {
                if sup & bit != 0 {
                    let mut s = SettingSpec::toggle(id, section::KEYBOARD, label);
                    s.help = Some("デバイス側でこのキーを無効にします".into());
                    caps.settings.push(s);
                }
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
        // 0x1814 / 0x1815: 接続先切替 (Easy-Switch)。
        if let Some(hs) = &self.hosts {
            let options = (0..hs.host_count)
                .map(|h| {
                    let mut label = format!("接続先{}", h + 1);
                    if let Some((name, empty)) = hs.slots.get(h as usize) {
                        if let Some(n) = name {
                            label.push_str(&format!(" ({n})"));
                        } else if *empty {
                            label.push_str(" (未接続)");
                        }
                    }
                    ChoiceOpt::new(h as i64, label)
                })
                .collect();
            let mut s = SettingSpec::choice(
                "host_switch",
                section::CONNECTION,
                "接続先 (Easy-Switch)",
                options,
            );
            s.help = Some("ペアリング済みの別の PC へ切り替えます".into());
            s.confirm = Some(
                "切り替えると、このデバイスはこの PC から切断されます。戻るには本体側の Easy-Switch ボタン/キーで操作してください。"
                    .into(),
            );
            caps.settings.push(s);
        }
        // ボタン・キーの割り当て (0x1B04)。選択肢は自機のコントロール一覧 +
        // 「既定」。値 = 割り当て先の CID (0 = 既定)。キーボードの divert
        // 可能なキーには「無効」(-1) も出す (divert してホストが飲み込む)。
        let controls = refetch_controls_if_empty(&self.session, &self.controls);
        let is_mouse = is_mouse_device(kind, &controls);
        if !controls.is_empty() {
            let sec = if kind == DeviceKind::Keyboard {
                section::KEYBOARD
            } else {
                section::CLICK
            };
            let mut options = vec![ChoiceOpt::new(0, "既定")];
            options.extend(
                controls
                    .iter()
                    .map(|c| ChoiceOpt::new(c.cid as i64, control_label(c.cid))),
            );
            for c in &controls {
                let can_disable = kind == DeviceKind::Keyboard && c.divertable();
                let mut opts = options.clone();
                if can_disable {
                    opts.insert(1, ChoiceOpt::new(-1, "無効"));
                }
                if is_mouse {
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
                if is_mouse {
                    s.help = Some(
                        "「キー: …」の割り当ては、このアプリが起動している間だけ効きます"
                            .into(),
                    );
                }
                caps.settings.push(s);
            }
        }
        // 0x1C00: 永続割り当て (デバイス本体に保存)。
        if let Some(ps) = self
            .persist
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            let sec = if kind == DeviceKind::Keyboard {
                section::KEYBOARD
            } else {
                section::CLICK
            };
            for &cid in &ps.cids {
                let opts = persist_options_for(ps.caps, cid, ps.actions.get(&cid));
                let mut s = SettingSpec::choice(
                    &format!("persist_{cid:04x}"),
                    sec,
                    &format!("{} の永続割り当て", control_label(cid)),
                    opts,
                );
                s.help = Some(
                    "デバイス本体に保存される永続割り当てです。このアプリがない PC でも有効です。すべての接続先スロットに同じ割り当てを書き込みます。「無効」にするとそのボタン/キーは効かなくなります (戻すときは「既定」)。一時的な割り当て (キー割り当て等) が有効な間はそちらが優先されます。プリセットや自動化では変更されません。"
                        .into(),
                );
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
            // 希望値が未設定のときだけ読み取り値で初期化する。再接続直後の
            // 読みは既定に戻った値なので、希望値を上書きしてはいけない
            // (希望値は適用時にだけ更新される)。
            self.wake.remember_pointer_speed_if_unset(v);
            settings.insert("pointer_speed".to_string(), SettingValue::Num(v));
        }
        if let Some(sup) = self.disable_keys_supported {
            if let Ok(mask) = self.session.disable_keys() {
                for &(bit, id, _) in DISABLE_KEY_SPECS {
                    if sup & bit != 0 {
                        settings.insert(id.to_string(), SettingValue::Bool(mask & bit != 0));
                    }
                }
            }
        }
        if self.hosts.is_some() {
            if let Ok((_count, current)) = self.session.host_info() {
                settings.insert("host_switch".to_string(), SettingValue::Choice(current as i64));
            }
        }
        let kind = self.info.lock().unwrap_or_else(|p| p.into_inner()).kind;
        let controls = refetch_controls_if_empty(&self.session, &self.controls);
        let is_mouse = self.is_mouse(&controls);
        // 睡眠中に open して初期読みが失敗していた場合、起床後の read で
        // 永続割り当てを取り直す (マウスの自動修復を効かせるため)。
        let persist_missing = self
            .persist
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_none();
        if is_mouse && persist_missing {
            if let Some(ps) = load_persist_state(&self.session, true) {
                *self.persist.lock().unwrap_or_else(|p| p.into_inner()) = Some(ps);
            }
        }
        let persist_cids = self
            .persist
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|ps| ps.cids.clone())
            .unwrap_or_default();
        for cid in persist_cids {
            if let Ok(a) = self.session.persistent_action(cid, 0xFF) {
                // マウスでは既定状態のものを明示書き込みで修復する
                // (書き込み後は status = 1 になるため実質 1 回だけ)。
                let a = if is_mouse {
                    repair_persist_if_default(&self.session, cid, a)
                } else {
                    a
                };
                let choice = persist_encode(cid, a.action, a.value, a.status);
                settings.insert(format!("persist_{cid:04x}"), SettingValue::Choice(choice));
                if let Some(ps) = self.persist.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
                    ps.actions.insert(cid, a);
                }
            }
        }
        for c in &controls {
            if let Ok((flags, tid)) = self.session.control_reporting(c.cid) {
                let can_disable = kind == DeviceKind::Keyboard && c.divertable();
                let mut choice = choice_for_reporting(c.cid, flags, tid, can_disable);
                if is_mouse {
                    // キー割り当て中は、ファームの報告 (割り当て先 = 自分
                    // 自身 + divert) からはどのキーか分からないため、
                    // ドライバが覚えている選択肢を返す。報告と食い違う
                    // 記憶 (divert が落ちている等) は捨てる。
                    let diverted = flags & 0x01 != 0;
                    let key_assigned = {
                        let mut map = self.key_assign.lock().unwrap_or_else(|p| p.into_inner());
                        if diverted && tid == c.cid {
                            if let Some(&kc) = map.get(&c.cid) {
                                choice = kc;
                                true
                            } else {
                                false
                            }
                        } else {
                            map.remove(&c.cid);
                            false
                        }
                    };
                    // 記憶に無いのに divert/persist/rawXY が立っていれば自己修復する
                    // (クリア済みなら書き込まず、ポーリングの書き込み連打を避ける)。
                    if flags & 0x15 != 0 {
                        if let Some(target_tid) =
                            mouse_normalize_target(c.cid, flags, tid, key_assigned)
                        {
                            let _ = self
                                .session
                                .set_control_task_and_divert(c.cid, target_tid, false);
                        }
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

    fn read_settings(&self, ids: &[String]) -> HubResult<DeviceState> {
        // 揮発性設定の定期修復用に、指定項目だけを往復最小で読む。
        // 読めなかった項目は入れない (スリープ中は空になり、呼び出し側が
        // 「不明」として書き込みを保留する)。
        let mut settings = BTreeMap::new();
        let kind = self.info.lock().unwrap_or_else(|p| p.into_inner()).kind;
        let controls = refetch_controls_if_empty(&self.session, &self.controls);
        let is_mouse = self.is_mouse(&controls);
        for id in ids {
            match id.as_str() {
                "pointer_speed" => {
                    if let Ok(v) = self.session.pointer_speed() {
                        settings.insert(id.clone(), SettingValue::Num(v));
                    }
                }
                "fn_swap" => {
                    if let Ok(v) = self.session.fn_swap() {
                        settings.insert(id.clone(), SettingValue::Bool(v));
                    }
                }
                _ => {
                    let Some(cid) = id
                        .strip_prefix("reprog_")
                        .and_then(|h| u16::from_str_radix(h, 16).ok())
                    else {
                        continue;
                    };
                    if let Ok((flags, tid)) = self.session.control_reporting(cid) {
                        let can_disable = kind == DeviceKind::Keyboard
                            && controls
                                .iter()
                                .find(|c| c.cid == cid)
                                .is_some_and(|c| c.divertable());
                        let mut choice = choice_for_reporting(cid, flags, tid, can_disable);
                        if is_mouse {
                            // キー割り当ては divert が立っている間だけ記憶を返す
                            // (read() と同じ判定。divert が落ちていれば既定に見え、
                            // 修復側がキー割り当てを書き戻す)。
                            let diverted = flags & 0x01 != 0;
                            if diverted && tid == cid {
                                if let Some(&kc) = self
                                    .key_assign
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .get(&cid)
                                {
                                    choice = kc;
                                }
                            }
                        }
                        settings.insert(id.clone(), SettingValue::Choice(choice));
                    }
                }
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
                "host_switch" => {
                    let choice = value.as_choice();
                    if !(0..=254).contains(&choice) {
                        return Err(HubError::Invalid(format!(
                            "接続先の値が不正です: {choice}"
                        )));
                    }
                    self.session.switch_host_guarded(choice as u8)
                }
                id_str if disable_key_bit(id_str).is_some() => {
                    let bit = disable_key_bit(id_str).unwrap();
                    let sup = self
                        .disable_keys_supported
                        .ok_or(HubError::Unsupported("キー無効化"))?;
                    if sup & bit == 0 {
                        return Err(HubError::Unsupported("そのキーの無効化"));
                    }
                    let on = value.as_bool();
                    for _ in 0..3 {
                        let cur = self.session.disable_keys_retry()?;
                        let next = apply_disable_bit(cur, bit, on);
                        self.session.set_disable_keys(next)?;
                        let got = self.session.disable_keys()?;
                        if (got & bit != 0) == on {
                            return Ok(());
                        }
                    }
                    Err(HubError::Protocol(
                        "キー無効化の読み戻しが一致しない".into(),
                    ))
                }
                id_str if id_str.starts_with("persist_") => {
                    let cid = id_str
                        .strip_prefix("persist_")
                        .and_then(|h| u16::from_str_radix(h, 16).ok())
                        .ok_or(HubError::Unsupported("永続割り当て"))?;
                    let (pcaps, host_count) = {
                        let guard = self.persist.lock().unwrap_or_else(|p| p.into_inner());
                        let ps = guard
                            .as_ref()
                            .ok_or(HubError::Unsupported("永続割り当て"))?;
                        if !ps.cids.contains(&cid) {
                            return Err(HubError::Unsupported("永続割り当て CID"));
                        }
                        (ps.caps, ps.host_count)
                    };
                    let choice = value.as_choice();
                    let decoded = persist_decode(choice)?;
                    if let Some((action, _)) = decoded {
                        if !persist_action_allowed(pcaps, action) {
                            return Err(HubError::Invalid(format!(
                                "このデバイスはアクション種別 {action} に対応していません"
                            )));
                        }
                    }
                    let targets: Vec<u8> = if host_count == 0 {
                        vec![0xFF]
                    } else {
                        (0..host_count).collect()
                    };
                    let got =
                        apply_persist_choice(&self.session, cid, &targets, choice, decoded)?;
                    if let Some(ps) = self
                        .persist
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .as_mut()
                    {
                        ps.actions.insert(cid, got);
                    }
                    Ok(())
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
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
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

    fn lock_keys(&self) -> HubResult<LockKeys> {
        if !self.has_lock_keys {
            return Err(HubError::Unsupported("lock_keys"));
        }
        match self.session.lock_keys() {
            Ok(lk) => {
                *self.lock_keys.lock().unwrap_or_else(|p| p.into_inner()) = Some(lk);
                Ok(lk)
            }
            Err(e) => {
                if let Some(cached) = *self.lock_keys.lock().unwrap_or_else(|p| p.into_inner()) {
                    Ok(cached)
                } else {
                    Err(e)
                }
            }
        }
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

    /// 全件の ROOT getFeature 照合応答を id 昇順 (BTreeMap 順) で積む。
    fn queue_root_verify(ch: &Channel, slot: u8, features: &[(u16, u8)]) {
        let map: BTreeMap<u16, u8> = features.iter().copied().collect();
        for idx in map.values() {
            ch.mock_reply(&frame(slot, 0, SW_ID, &[*idx]));
        }
    }

    /// 0x1B04 が index 5 にある表の列挙応答を積む (照合込み)。
    fn queue_reprog_feature_map(ch: &Channel, slot: u8) {
        ch.mock_reply(&frame(slot, 0, SW_ID, &[1, 0]));
        ch.mock_reply(&frame(slot, 1, SW_ID, &[6]));
        ch.mock_reply(&frame(slot, 1, 0x10 | SW_ID, &[0x00, 0x00, 0]));
        ch.mock_reply(&frame(slot, 1, 0x10 | SW_ID, &[0x00, 0x01, 0]));
        ch.mock_reply(&frame(slot, 1, 0x10 | SW_ID, &[0x10, 0x00, 0]));
        ch.mock_reply(&frame(slot, 1, 0x10 | SW_ID, &[0x40, 0xA3, 0]));
        ch.mock_reply(&frame(slot, 1, 0x10 | SW_ID, &[0x00, 0x03, 0]));
        ch.mock_reply(&frame(slot, 1, 0x10 | SW_ID, &[0x1B, 0x04, 0]));
        queue_root_verify(
            ch,
            slot,
            &[
                (F_ROOT, 0),
                (F_FEATURE_SET, 1),
                (F_BATTERY_STATUS, 2),
                (F_K375S_FN_INVERSION, 3),
                (F_DEVICE_FW_VERSION, 4),
                (F_REPROG_CONTROLS_V4, 5),
            ],
        );
    }

    /// FEATURE_SET 発見の往復を積んだモックセッション。
    /// features: ROOT, FEATURE_SET(1), BATTERY(0x1000), FN(0x40A3), FW(0x0003)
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
        // 照合: map は BTreeMap (id 昇順): 0000→0, 0001→1, 0003→4, 1000→2, 40A3→3。
        queue_root_verify(
            &ch,
            slot,
            &[
                (F_ROOT, 0),
                (F_FEATURE_SET, 1),
                (F_BATTERY_STATUS, 2),
                (F_K375S_FN_INVERSION, 3),
                (F_DEVICE_FW_VERSION, 4),
            ],
        );
        (Session::new(ch.clone(), slot), ch)
    }

    #[test]
    fn feature_map_timeout_retries_and_discards_stale_reply() {
        let slot = 2;
        let ch = Arc::new(Channel::mock());
        let ids = [
            F_ROOT,
            F_FEATURE_SET,
            F_BATTERY_STATUS,
            F_K375S_FN_INVERSION,
            F_DEVICE_FW_VERSION,
        ];
        let reply_id = |id: u16| frame(slot, 1, 0x10 | SW_ID, &[(id >> 8) as u8, id as u8, 0]);
        // 試行 1: i=3 でタイムアウト。
        ch.mock_reply(&frame(slot, 0, SW_ID, &[1, 0]));
        ch.mock_reply(&frame(slot, 1, SW_ID, &[5]));
        for id in ids.iter().take(3) {
            ch.mock_reply(&reply_id(*id));
        }
        ch.mock_reply_timeout();
        // 試行 2: 遅れて届いた i=3 の応答が先頭に割り込む (feature 1/fn1 は
        // ROOT getFeature の照合に合わないので読み捨てられる)。
        ch.mock_reply(&reply_id(ids[3]));
        ch.mock_reply(&frame(slot, 0, SW_ID, &[1, 0]));
        ch.mock_reply(&frame(slot, 1, SW_ID, &[5]));
        for id in &ids {
            ch.mock_reply(&reply_id(*id));
        }
        queue_root_verify(
            &ch,
            slot,
            &[
                (F_ROOT, 0),
                (F_FEATURE_SET, 1),
                (F_BATTERY_STATUS, 2),
                (F_K375S_FN_INVERSION, 3),
                (F_DEVICE_FW_VERSION, 4),
            ],
        );
        let s = Session::new(ch, slot);
        let map = s.feature_map().unwrap();
        assert_eq!(map[&F_FEATURE_SET], 1);
        assert_eq!(map[&F_BATTERY_STATUS], 2);
        assert_eq!(map[&F_K375S_FN_INVERSION], 3);
        assert_eq!(map[&F_DEVICE_FW_VERSION], 4);
        assert_eq!(map.len(), 5);
    }

    #[test]
    fn feature_map_verification_detects_shifted_map_and_retries() {
        let slot = 1;
        let ch = Arc::new(Channel::mock());
        let reply_id = |id: u16| frame(slot, 1, 0x10 | SW_ID, &[(id >> 8) as u8, id as u8, 0]);
        // 試行 1: 列挙応答が 1 つずれて返る (index 2 と 3 の id が入れ替わる)。
        // 一見妥当な表 (件数・ROOT・FEATURE_SET は正しい) になるが、ROOT 照合で
        // index 2 の 0x1000 が実際は 3 だと分かり失敗する。
        ch.mock_reply(&frame(slot, 0, SW_ID, &[1, 0]));
        ch.mock_reply(&frame(slot, 1, SW_ID, &[4]));
        ch.mock_reply(&reply_id(F_ROOT));
        ch.mock_reply(&reply_id(F_FEATURE_SET));
        ch.mock_reply(&reply_id(F_BATTERY_STATUS)); // index 2 に 0x1000
        ch.mock_reply(&reply_id(F_POINTER_SPEED)); // index 3 に 0x2205
        // 照合は id 昇順: 0000→0, 0001→1, 1000→実際は 3 (期待 2 で不一致)。
        ch.mock_reply(&frame(slot, 0, SW_ID, &[0]));
        ch.mock_reply(&frame(slot, 0, SW_ID, &[1]));
        ch.mock_reply(&frame(slot, 0, SW_ID, &[3]));
        // 試行 2: 正しい列挙と照合。
        ch.mock_reply(&frame(slot, 0, SW_ID, &[1, 0]));
        ch.mock_reply(&frame(slot, 1, SW_ID, &[4]));
        ch.mock_reply(&reply_id(F_ROOT));
        ch.mock_reply(&reply_id(F_FEATURE_SET));
        ch.mock_reply(&reply_id(F_POINTER_SPEED)); // 実際は index 2
        ch.mock_reply(&reply_id(F_BATTERY_STATUS)); // 実際は index 3
        queue_root_verify(
            &ch,
            slot,
            &[
                (F_ROOT, 0),
                (F_FEATURE_SET, 1),
                (F_BATTERY_STATUS, 3),
                (F_POINTER_SPEED, 2),
            ],
        );
        let s = Session::new(ch, slot);
        let map = s.feature_map().unwrap();
        assert_eq!(map[&F_POINTER_SPEED], 2);
        assert_eq!(map[&F_BATTERY_STATUS], 3);
        assert_eq!(map.len(), 4);
    }

    #[test]
    fn feature_map_first_root_disconnect_does_not_retry() {
        let slot = 1;
        let ch = Arc::new(Channel::mock());
        ch.mock_reply_timeout();
        let s = Session::new(ch.clone(), slot);
        let e = s.feature_map().unwrap_err();
        assert!(matches!(e, HubError::Disconnected), "{e:?}");
        assert_eq!(ch.mock_sent().len(), 1);
    }

    #[test]
    fn protocol_error_includes_feature_id_and_verifies_cache() {
        let (s, ch) = mock_session(1);
        s.feature_map().unwrap();
        assert_eq!(s.cached_feature_idx(F_BATTERY_STATUS), Some(2));
        // ROOT が同じ index を返す = 正当な引数/機能エラーなのでキャッシュ維持。
        ch.mock_reply(&[0x11, 1, 0xFF, 2, SW_ID, 2]);
        ch.mock_reply(&frame(1, 0, SW_ID, &[2]));
        let e = s.call(F_BATTERY_STATUS, 0, &[]).unwrap_err();
        let msg = e.to_string();
        assert!(
            msg.contains("feature 0x1000 index 2, function 0"),
            "{msg}"
        );
        assert!(msg.contains("code 2 (Invalid argument)"), "{msg}");
        assert_eq!(s.cached_feature_idx(F_BATTERY_STATUS), Some(2));

        // ROOT が別の index を返す = 表がずれているので無効化。
        ch.mock_reply(&[0x11, 1, 0xFF, 2, SW_ID, 6]);
        ch.mock_reply(&frame(1, 0, SW_ID, &[7]));
        let e = s.call(F_BATTERY_STATUS, 0, &[]).unwrap_err();
        assert!(e.to_string().contains("code 6 (Invalid feature index)"));
        assert_eq!(s.cached_feature_idx(F_BATTERY_STATUS), None);

        // 照合要求自体が失敗しても無効化する。
        let (s3, ch3) = mock_session(1);
        s3.feature_map().unwrap();
        ch3.mock_reply(&[0x11, 1, 0xFF, 2, SW_ID, 2]);
        ch3.mock_reply_timeout();
        let e3 = s3.call(F_BATTERY_STATUS, 0, &[]).unwrap_err();
        assert!(e3.to_string().contains("code 2 (Invalid argument)"));
        assert_eq!(s3.cached_feature_idx(F_BATTERY_STATUS), None);

        // ROOT が 0 (未対応) を返した場合も無効化。
        let (s4, ch4) = mock_session(1);
        s4.feature_map().unwrap();
        ch4.mock_reply(&[0x11, 1, 0xFF, 2, SW_ID, 2]);
        ch4.mock_reply(&frame(1, 0, SW_ID, &[0]));
        let _ = s4.call(F_BATTERY_STATUS, 0, &[]).unwrap_err();
        assert_eq!(s4.cached_feature_idx(F_BATTERY_STATUS), None);

        // 未知コードは括弧を付けない。
        let ch2 = Arc::new(Channel::mock());
        ch2.mock_reply(&[0x11, 1, 0xFF, 2, SW_ID, 99]);
        let s2 = Session::new(ch2, 1);
        let e2 = s2
            .request_ctx(2, 0, &[], Some(F_BATTERY_STATUS))
            .unwrap_err();
        let msg2 = e2.to_string();
        assert!(msg2.contains("code 99"), "{msg2}");
        assert!(!msg2.contains("code 99 ("), "{msg2}");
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
        queue_reprog_feature_map(&ch, slot);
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
        // 自分自身への割り当て + divert/persist/rawXY 中 = 「無効」(-1)。
        assert_eq!(choice_for_reporting(0x00D4, 0x01, 0x00D4, true), -1);
        assert_eq!(choice_for_reporting(0x00D4, 0x04, 0x00D4, true), -1);
        assert_eq!(choice_for_reporting(0x00D4, 0x10, 0x00D4, true), -1);
        assert_eq!(choice_for_reporting(0x00D4, 0x15, 0x00D4, true), -1);
        // すべて落ちていれば同じ割り当てでも「既定」。
        assert_eq!(choice_for_reporting(0x00D4, 0x00, 0x00D4, true), 0);
        // 無効にできない側 (マウス等) は divert/persist/rawXY があっても「既定」。
        assert_eq!(choice_for_reporting(0x0053, 0x01, 0x0053, false), 0);
        assert_eq!(choice_for_reporting(0x0053, 0x04, 0x0053, false), 0);
        assert_eq!(choice_for_reporting(0x0053, 0x10, 0x0053, false), 0);
        // カスタム割り当てはフラグの有無によらずその値。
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
        // 有効化: divert(1), persist(0), rawXY(0) + 各 valid (0x2B)。
        assert_eq!(divert_flags(0x00, true), 0x2B);
        assert_eq!(divert_flags(0x14, true), 0x2B);
        // 解除: divert(0), persist(0), rawXY(0) + 各 valid (0x2A)。
        assert_eq!(divert_flags(0x01, false), 0x2A);
        assert_eq!(divert_flags(0x00, false), 0x2A);
        assert_eq!(divert_flags(0x15, false), 0x2A);
        // 上位 2 ビット (bit6-7) のみ保つ。bit5 は rvalid として常に立つ。
        assert_eq!(divert_flags(0xC0, true), 0xEB);
        assert_eq!(divert_flags(0xD5, false), 0xEA);
        assert_eq!(divert_flags(0x40, true), 0x6B);
        assert_eq!(divert_flags(0x81, false), 0xAA);
        // 従来形式 (フォールバック用)。
        assert_eq!(divert_flags_legacy(0x20, true), 0x23);
        assert_eq!(divert_flags_legacy(0x21, false), 0x22);
    }

    #[test]
    fn mouse_flag_and_normalize_target_helper() {
        // K860 の検索キー (0x7A): bit0=0 → マウスではない。
        let kb = ReprogControl { cid: 0x00D4, tid: 0x00B1, raw: vec![0x7A, 0x06] };
        assert!(!kb.is_mouse());
        // MX Ergo の左ボタン (0x11): bit0=1 → マウス。
        let ms = ReprogControl { cid: 0x0050, tid: 0x0038, raw: vec![0x11, 0x00] };
        assert!(ms.is_mouse());
        // raw が空でもパニックせず false。
        let empty = ReprogControl { cid: 0x0050, tid: 0x0038, raw: vec![] };
        assert!(!empty.is_mouse());

        assert!(is_mouse_device(DeviceKind::Mouse, &[kb.clone()]));
        assert!(is_mouse_device(DeviceKind::Other, &[ms.clone()]));
        assert!(!is_mouse_device(DeviceKind::Keyboard, &[kb]));

        // 正規化判定: キー割り当て中は None。
        assert_eq!(mouse_normalize_target(0x0053, 0x01, 0x0053, true), None);
        // 既定 (tid=0 / tid=cid) でもラッチ解除のため cid を返す。
        assert_eq!(mouse_normalize_target(0x0053, 0x00, 0x0000, false), Some(0x0053));
        assert_eq!(mouse_normalize_target(0x0053, 0x00, 0x0053, false), Some(0x0053));
        assert_eq!(mouse_normalize_target(0x0053, 0x15, 0x0053, false), Some(0x0053));
        // カスタム割り当ては tid を保持する。
        assert_eq!(mouse_normalize_target(0x0053, 0x05, 0x0056, false), Some(0x0056));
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
        // 有効化: fn2 (フラグ 0x00) → fn3 はフラグ 0x2B で書く →
        // 読み戻し (フラグ 0x01・persist/rawXY 0・割り当て先一致) で確認。
        ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0xD4, 0x00, 0x00, 0x0A]));
        ch.mock_reply(&frame(1, 5, 0x30 | SW_ID, &[]));
        ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0xD4, 0x01, 0x00, 0xE5]));
        s.set_control_task_and_divert(0x00D4, 0x00E5, true).unwrap();
        let sent = ch.mock_sent();
        assert_eq!(
            &sent[base + 1][..9],
            &[0x11, 1, 5, 0x30 | SW_ID, 0x00, 0xD4, 0x2B, 0x00, 0xE5]
        );
        // 解除: fn2 (フラグ 0x15) → fn3 はフラグ 0x2A で書く →
        // 読み戻し (フラグ 0x00・割り当て先一致) で確認。
        ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0xD4, 0x15, 0x00, 0xE5]));
        ch.mock_reply(&frame(1, 5, 0x30 | SW_ID, &[]));
        ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0xD4, 0x00, 0x00, 0xD4]));
        s.set_control_task_and_divert(0x00D4, 0x00D4, false).unwrap();
        let sent = ch.mock_sent();
        assert_eq!(
            &sent[base + 4][..9],
            &[0x11, 1, 5, 0x30 | SW_ID, 0x00, 0xD4, 0x2A, 0x00, 0xD4]
        );
    }

    #[test]
    fn set_control_task_and_divert_falls_back_to_legacy_on_error() {
        let (s, ch) = mock_session_reprog(1);
        let base = ch.mock_sent().len();
        // fn2 (フラグ 0x05) → 0x2A の fn3 がエラー → 従来形式 0x06 で再送 →
        // 読み戻しは bit0 と tid のみ確認 (persist=0x04 が残っていても成功)。
        ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x05, 0x00, 0x53]));
        ch.mock_reply(&[0x11, 1, 0xFF, 5, 0x30 | SW_ID, 2]);
        // HID++ エラー後の ROOT 照合で index 5 が正しいと確認 → 表は維持。
        ch.mock_reply(&frame(1, 0, SW_ID, &[5]));
        ch.mock_reply(&frame(1, 5, 0x30 | SW_ID, &[]));
        ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x04, 0x00, 0x53]));
        s.set_control_task_and_divert(0x0053, 0x0053, false).unwrap();
        let sent = ch.mock_sent();
        assert_eq!(
            &sent[base + 1][..9],
            &[0x11, 1, 5, 0x30 | SW_ID, 0x00, 0x53, 0x2A, 0x00, 0x53]
        );
        assert_eq!(
            &sent[base + 3][..9],
            &[0x11, 1, 5, 0x30 | SW_ID, 0x00, 0x53, 0x06, 0x00, 0x53]
        );
    }

    #[test]
    fn set_control_task_and_divert_checks_persist_and_rawxy_bits() {
        let (s, ch) = mock_session_reprog(1);
        // 1回目: bit0 は 0 でも persist(bit2) が残っていれば不一致でやり直す。
        ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x04, 0x00, 0x53]));
        ch.mock_reply(&frame(1, 5, 0x30 | SW_ID, &[]));
        ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x04, 0x00, 0x53]));
        // 2回目: 0x14 (persist|rawXY) が両方落ちて成功。
        ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x14, 0x00, 0x53]));
        ch.mock_reply(&frame(1, 5, 0x30 | SW_ID, &[]));
        ch.mock_reply(&frame(1, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x00, 0x00, 0x53]));
        s.set_control_task_and_divert(0x0053, 0x0053, false).unwrap();
        let sent = ch.mock_sent();
        let writes = sent.iter().filter(|f| f[3] == (0x30 | SW_ID)).count();
        assert_eq!(writes, 2);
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


    fn test_device_info(kind: DeviceKind) -> DeviceInfo {
        DeviceInfo {
            id: DeviceId("test".into()),
            kind,
            name: "MX Ergo".into(),
            vendor: "Logitech".into(),
            model: "mx-ergo".into(),
            vid: 0x046d,
            pid: 0xc52b,
            transport: Transport::Wireless24G,
            firmware: None,
            dongle_firmware: None,
            serial: None,
            driver: DriverKind::Hidpp,
            battery: None,
            supported: true,
            asleep: false,
            board_id: None,
        }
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
        let test_info = test_device_info(DeviceKind::Mouse);
        let wake = WakeShared {
            session: Arc::new(s),
            info: Arc::new(Mutex::new(test_info)),
            controls: Arc::new(Mutex::new(Vec::new())),
            key_assign: Arc::new(Mutex::new(HashMap::new())),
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
        // キーボードは正規化対象外。保存値も無ければ通知だけになる。
        let test_info = test_device_info(DeviceKind::Keyboard);
        let wake = WakeShared {
            session: Arc::new(s),
            info: Arc::new(Mutex::new(test_info)),
            controls: Arc::new(Mutex::new(Vec::new())),
            key_assign: Arc::new(Mutex::new(HashMap::new())),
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

    #[test]
    fn pointer_speed_desired_not_overwritten_by_read_value() {
        let (s, _ch) = mock_session(4);
        let wake = WakeShared {
            session: Arc::new(s),
            info: Arc::new(Mutex::new(test_device_info(DeviceKind::Mouse))),
            controls: Arc::new(Mutex::new(Vec::new())),
            key_assign: Arc::new(Mutex::new(HashMap::new())),
            pointer_speed: Mutex::new(None),
            fn_pin: Arc::new(FnPin {
                enabled: AtomicBool::new(false),
                target: AtomicBool::new(false),
            }),
            on_woke: None,
            last_wake: Mutex::new(None),
        };
        // 未設定なら読み取り値で初期化する。
        wake.remember_pointer_speed_if_unset(1.0);
        assert_eq!(*wake.pointer_speed.lock().unwrap(), Some(1.0));
        // 適用で希望値が決まった後は、再接続直後の読み (既定値) で壊れない。
        wake.remember_pointer_speed(3.0);
        wake.remember_pointer_speed_if_unset(1.0);
        assert_eq!(*wake.pointer_speed.lock().unwrap(), Some(3.0));
    }

    #[test]
    fn wake_pointer_speed_write_failure_allows_retry_on_next_notification() {
        let (s, ch) = mock_session(4);
        *s.features.lock().unwrap() = Some(BTreeMap::from([(F_POINTER_SPEED, 13u8)]));
        let wake = WakeShared {
            session: Arc::new(s),
            info: Arc::new(Mutex::new(test_device_info(DeviceKind::Keyboard))),
            controls: Arc::new(Mutex::new(Vec::new())),
            key_assign: Arc::new(Mutex::new(HashMap::new())),
            pointer_speed: Mutex::new(Some(3.0)),
            fn_pin: Arc::new(FnPin {
                enabled: AtomicBool::new(false),
                target: AtomicBool::new(false),
            }),
            on_woke: None,
            last_wake: Mutex::new(None),
        };
        let base = ch.mock_sent().len();
        // 1 回目の起床通知: 書き込みがエラーになる。
        ch.mock_reply(&[0x11, 4, 0xFF, 13, 0x10 | SW_ID, 2]);
        // エラー後の ROOT 照合で index 13 が正しいと確認。
        ch.mock_reply(&frame(4, 0, SW_ID, &[13]));
        wake.handle_wake();
        assert_eq!(ch.mock_sent().len(), base + 2);
        // デバウンス内でも、失敗していれば次の通知で再試行する。
        ch.mock_reply(&frame(4, 13, 0x10 | SW_ID, &[]));
        wake.handle_wake();
        let sent = ch.mock_sent();
        assert_eq!(sent.len(), base + 3);
        // 3.0 倍 = 0x0300。
        assert_eq!(
            &sent[base + 2][..6],
            &[0x11, 4, 13, 0x10 | SW_ID, 0x03, 0x00]
        );
        // 成功した後は通常どおりデバウンスで二重発火を寄せる。
        wake.handle_wake();
        assert_eq!(ch.mock_sent().len(), base + 3);
    }

    #[test]
    fn cached_feature_idx_only_uses_cached_map() {
        let (s, _ch) = mock_session(4);
        // 表が引けていない間は None (実機には聞かない)。
        assert_eq!(s.cached_feature_idx(F_WIRELESS_DEVICE_STATUS), None);
        *s.features.lock().unwrap() =
            Some(BTreeMap::from([(F_WIRELESS_DEVICE_STATUS, 4u8)]));
        assert_eq!(s.cached_feature_idx(F_WIRELESS_DEVICE_STATUS), Some(4));
        assert_eq!(s.cached_feature_idx(F_POINTER_SPEED), None);
    }

    #[test]
    fn wake_normalizes_mouse_controls_and_skips_key_assigned() {
        let (s, ch) = mock_session_reprog(4);
        let test_info = test_device_info(DeviceKind::Mouse);
        let controls = vec![
            // 0x0052: キー割り当て中 → スキップ。
            ReprogControl { cid: 0x0052, tid: 0x003A, raw: vec![0x71] },
            // 0x0053: flags=0x00 tid=0x0000 (既定) → own cid (0x0053) + 0x2A を書く。
            ReprogControl { cid: 0x0053, tid: 0x003C, raw: vec![0x71] },
            // 0x0056: カスタム割り当て tid=0x0052 → tid を保って 0x2A を書く。
            ReprogControl { cid: 0x0056, tid: 0x003D, raw: vec![0x71] },
        ];
        let mut ka = HashMap::new();
        ka.insert(0x0052, key_task_choice(0x51));
        let woke_count = Arc::new(Mutex::new(0usize));
        let counter = woke_count.clone();
        let wake = WakeShared {
            session: Arc::new(s),
            info: Arc::new(Mutex::new(test_info)),
            controls: Arc::new(Mutex::new(controls)),
            key_assign: Arc::new(Mutex::new(ka)),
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
        // 0x0052: fn2 読みのみ (スキップ)。
        ch.mock_reply(&frame(4, 5, 0x20 | SW_ID, &[0x00, 0x52, 0x01, 0x00, 0x52]));
        // 0x0053: fn2 読み (0x00, 0x0000) → current_flags → fn3(0x2A, 0x0053) → readback。
        ch.mock_reply(&frame(4, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x00, 0x00, 0x00]));
        ch.mock_reply(&frame(4, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x00, 0x00, 0x00]));
        ch.mock_reply(&frame(4, 5, 0x30 | SW_ID, &[]));
        ch.mock_reply(&frame(4, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x00, 0x00, 0x53]));
        // 0x0056: fn2 読み (0x05, 0x0052) → current_flags → fn3(0x2A, 0x0052) → readback。
        ch.mock_reply(&frame(4, 5, 0x20 | SW_ID, &[0x00, 0x56, 0x05, 0x00, 0x52]));
        ch.mock_reply(&frame(4, 5, 0x20 | SW_ID, &[0x00, 0x56, 0x05, 0x00, 0x52]));
        ch.mock_reply(&frame(4, 5, 0x30 | SW_ID, &[]));
        ch.mock_reply(&frame(4, 5, 0x20 | SW_ID, &[0x00, 0x56, 0x00, 0x00, 0x52]));

        wake.handle_wake();
        let sent = ch.mock_sent();
        let writes: Vec<&Vec<u8>> = sent[base..]
            .iter()
            .filter(|f| f[2] == 5 && f[3] == (0x30 | SW_ID))
            .collect();
        assert_eq!(writes.len(), 2);
        // 0x0053 は own cid + 0x2A。
        assert_eq!(
            &writes[0][..9],
            &[0x11, 4, 5, 0x30 | SW_ID, 0x00, 0x53, 0x2A, 0x00, 0x53]
        );
        // 0x0056 はカスタム tid (0x0052) を保持 + 0x2A。
        assert_eq!(
            &writes[1][..9],
            &[0x11, 4, 5, 0x30 | SW_ID, 0x00, 0x56, 0x2A, 0x00, 0x52]
        );
        assert_eq!(*woke_count.lock().unwrap(), 1);
    }

    #[test]
    fn wake_refetches_empty_controls_before_normalizing() {
        let (s, ch) = mock_session_reprog(4);
        let test_info = test_device_info(DeviceKind::Other);
        let controls_cache = Arc::new(Mutex::new(Vec::new()));
        let wake = WakeShared {
            session: Arc::new(s),
            info: Arc::new(Mutex::new(test_info)),
            controls: controls_cache.clone(),
            key_assign: Arc::new(Mutex::new(HashMap::new())),
            pointer_speed: Mutex::new(None),
            fn_pin: Arc::new(FnPin {
                enabled: AtomicBool::new(false),
                target: AtomicBool::new(false),
            }),
            on_woke: None,
            last_wake: Mutex::new(None),
        };
        let base = ch.mock_sent().len();
        // reprog_controls(): count=1, item0=0x0053 (raw[0]=0x11 mouse flag)
        ch.mock_reply(&frame(4, 5, SW_ID, &[1]));
        ch.mock_reply(&frame(4, 5, 0x10 | SW_ID, &[0x00, 0x53, 0x00, 0x3C, 0x11]));
        // normalize_mouse_controls(): fn2 → current_flags → fn3(0x2A, 0x0053) → readback
        ch.mock_reply(&frame(4, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x00, 0x00, 0x00]));
        ch.mock_reply(&frame(4, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x00, 0x00, 0x00]));
        ch.mock_reply(&frame(4, 5, 0x30 | SW_ID, &[]));
        ch.mock_reply(&frame(4, 5, 0x20 | SW_ID, &[0x00, 0x53, 0x00, 0x00, 0x53]));

        wake.handle_wake();
        assert_eq!(controls_cache.lock().unwrap().len(), 1);
        let sent = ch.mock_sent();
        let writes: Vec<&Vec<u8>> = sent[base..]
            .iter()
            .filter(|f| f[2] == 5 && f[3] == (0x30 | SW_ID))
            .collect();
        assert_eq!(writes.len(), 1);
        assert_eq!(
            &writes[0][..9],
            &[0x11, 4, 5, 0x30 | SW_ID, 0x00, 0x53, 0x2A, 0x00, 0x53]
        );
    }

    // ---------------------------------------------------------- Feature 1 テスト

    #[test]
    fn persist_encode_decode_roundtrip() {
        assert_eq!(persist_encode(0x0053, 2, 0x0008, 0x00), 0); // status bit0 == 0 → 既定
        // 明示既定 (status = 1 だが既定表と一致) も既定として表示する。
        assert_eq!(persist_encode(0x0053, 2, 0x0008, 0x01), 0);
        assert_eq!(persist_encode(0x005B, 6, 0x4000, 0x01), 0);
        assert_eq!(persist_encode(0x00ED, 2, 0x2000, 0x01), 0);
        assert_eq!(persist_encode(0x0053, 0, 0x0000, 0x01), -1); // Empty → 無効
        // 既定表と違う値・表に無い CID はカスタムとしてそのまま出す。
        assert_eq!(persist_encode(0x0053, 2, 0x0010, 0x01), (2 << 16) | 0x0010);
        assert_eq!(persist_encode(0x005D, 6, 0x4000, 0x01), (6 << 16) | 0x4000);
        assert_eq!(persist_encode(0x9999, 2, 0x0008, 0x01), (2 << 16) | 0x0008);
        assert_eq!(persist_encode(0x0053, 1, 0x0006, 0x01), (1 << 16) | 0x0006);
        // 既定表 (MX Ergo 実測)。
        assert_eq!(persist_default(0x0050), Some((2, 0x0001)));
        assert_eq!(persist_default(0x0051), Some((2, 0x0002)));
        assert_eq!(persist_default(0x0052), Some((2, 0x0004)));
        assert_eq!(persist_default(0x0056), Some((2, 0x0010)));
        assert_eq!(persist_default(0x005D), Some((6, 0x8000)));
        assert_eq!(persist_default(0x00D4), None);

        assert_eq!(persist_decode(0).unwrap(), None);
        assert_eq!(persist_decode(-1).unwrap(), Some((0, 0)));
        assert_eq!(persist_decode((2 << 16) | 0x0010).unwrap(), Some((2, 0x0010)));
        assert_eq!(persist_decode((6 << 16) | 0x8000).unwrap(), Some((6, 0x8000)));
        assert!(persist_decode(-2).is_err());
        assert!(persist_decode(1 << 24).is_err());
        assert!(persist_decode(10 << 16).is_err());
        assert!(persist_decode(0x0001).is_err()); // action 0 with non-zero value
    }

    #[test]
    fn persist_action_caps_bit_check() {
        // MX Ergo caps = 0x0023 (bit0 keyboard, bit1 mouse, bit5 horiz roller)
        let caps = 0x0023u16;
        assert!(persist_action_allowed(caps, 0)); // Empty always ok
        assert!(persist_action_allowed(caps, 1)); // keyboard bit0
        assert!(persist_action_allowed(caps, 2)); // mouse bit1
        assert!(!persist_action_allowed(caps, 3)); // X disp bit2
        assert!(!persist_action_allowed(caps, 5)); // vert roller bit4
        assert!(persist_action_allowed(caps, 6)); // horiz roller bit5
        assert!(!persist_action_allowed(caps, 7)); // consumer bit6
        assert!(!persist_action_allowed(caps, 10));
    }

    #[test]
    fn persist_matches_verification() {
        let def = PersistAction { host: 0, action: 2, value: 8, modifier: 0, status: 0 };
        // 明示既定: status = 1 だが戻る (0x0053) の既定値そのもの。
        let explicit_def = PersistAction { host: 0, action: 2, value: 8, modifier: 0, status: 1 };
        let empty = PersistAction { host: 0, action: 0, value: 0, modifier: 0, status: 1 };
        let fwd = PersistAction { host: 0, action: 2, value: 0x10, modifier: 0, status: 1 };
        assert!(persist_matches(0x0053, 0, &def));
        assert!(persist_matches(0x0053, 0, &explicit_def));
        // 同じ値でも進む (0x0056、既定 0x0010) にとってはカスタム。
        assert!(!persist_matches(0x0056, 0, &explicit_def));
        assert!(!persist_matches(0x0053, 0, &fwd));
        assert!(persist_matches(0x0053, -1, &empty));
        assert!(!persist_matches(0x0053, -1, &fwd));
        assert!(persist_matches(0x0053, (2 << 16) | 0x10, &fwd));
        assert!(!persist_matches(0x0053, (2 << 16) | 0x08, &fwd));
    }

    #[test]
    fn persist_keyboard_options_unique_and_complete() {
        let opts = persist_keyboard_options();
        let mut vals: Vec<i64> = opts.iter().map(|o| o.value).collect();
        assert!(vals.contains(&((1 << 16) | 0x04))); // A
        assert!(vals.contains(&((1 << 16) | 0x1D))); // Z
        assert!(vals.contains(&((1 << 16) | 0x28))); // Enter
        assert!(vals.contains(&((1 << 16) | 0x3A))); // F1
        assert!(vals.contains(&((1 << 16) | 0x45))); // F12
        assert!(vals.contains(&((1 << 16) | 0xE0))); // LCtrl
        assert!(vals.contains(&((1 << 16) | 0xE7))); // RWin
        vals.sort_unstable();
        vals.dedup();
        assert_eq!(vals.len(), opts.len());
    }

    #[test]
    fn persist_options_gates_by_caps_and_surfaces_modifier() {
        // mouse + horiz only (no keyboard)
        let opts = persist_options_for(0x0022, 0x0053, None);
        assert!(opts.iter().any(|o| o.value == 0));
        assert!(opts.iter().any(|o| o.value == -1));
        assert!(opts.iter().any(|o| o.value == (2 << 16) | 0x2000));
        assert!(opts.iter().any(|o| o.value == (6 << 16) | 0x4000));
        assert!(!opts.iter().any(|o| o.value == (1 << 16) | 0x04));

        // modifier != 0 (Ctrl+C) surfaced with modifier label
        let ctrl_c = PersistAction { host: 0, action: 1, value: 0x0006, modifier: 0x01, status: 1 };
        let opts_mod = persist_options_for(0x0023, 0x0053, Some(&ctrl_c));
        let found = opts_mod
            .iter()
            .find(|o| o.value == (1 << 16) | 0x0006)
            .unwrap();
        assert!(found.label.contains("修飾 01"), "{}", found.label);

        // unknown remapped action appended
        let unknown = PersistAction { host: 0, action: 7, value: 0x00E9, modifier: 0, status: 1 };
        let opts_unk = persist_options_for(0x0023, 0x0053, Some(&unknown));
        let found_unk = opts_unk
            .iter()
            .find(|o| o.value == (7 << 16) | 0x00E9)
            .unwrap();
        assert!(found_unk.label.contains("action 7 / value 00E9"));

        // 明示既定 (status = 1、既定値そのもの) では「現在」ラベルを足さない。
        let explicit_def = PersistAction { host: 0, action: 2, value: 0x0008, modifier: 0, status: 1 };
        let opts_def = persist_options_for(0x0022, 0x0053, Some(&explicit_def));
        assert!(!opts_def.iter().any(|o| o.label.contains("現在")));
        let def_opt = opts_def.iter().find(|o| o.value == 0).unwrap();
        assert_eq!(def_opt.label, "既定");
    }

    #[test]
    fn persist_session_echo_retry_and_frames() {
        let (s, ch) = mock_session(4);
        *s.features.lock().unwrap() = Some(BTreeMap::from([(F_PERSISTENT_REMAPPABLE, 11u8)]));
        // mismatched CID echo skipped, second reply accepted
        ch.mock_reply(&frame(4, 11, 0x30 | SW_ID, &[0x00, 0x50, 0x00, 0x02, 0x00, 0x01, 0x00, 0x00]));
        ch.mock_reply(&frame(4, 11, 0x30 | SW_ID, &[0x00, 0x53, 0x00, 0x02, 0x00, 0x10, 0x00, 0x01]));
        let a = s.persistent_action(0x0053, 0x00).unwrap();
        assert_eq!(a, PersistAction { host: 0, action: 2, value: 0x0010, modifier: 0, status: 1 });

        let base = ch.mock_sent().len();
        ch.mock_reply(&frame(4, 11, 0x40 | SW_ID, &[]));
        s.set_persistent_action(0x0053, 1, 2, 0x0010, 0).unwrap();
        ch.mock_reply(&frame(4, 11, 0x50 | SW_ID, &[]));
        s.reset_persistent_action(0x0053, 1).unwrap();
        let sent = ch.mock_sent();
        assert_eq!(
            &sent[base][..11],
            &[0x11, 4, 11, 0x40 | SW_ID, 0x00, 0x53, 1, 2, 0x00, 0x10, 0]
        );
        assert_eq!(
            &sent[base + 1][..7],
            &[0x11, 4, 11, 0x50 | SW_ID, 0x00, 0x53, 1]
        );
    }

    #[test]
    fn persist_repair_only_writes_default_state() {
        let (s, ch) = mock_session(4);
        *s.features.lock().unwrap() = Some(BTreeMap::from([(F_PERSISTENT_REMAPPABLE, 11u8)]));
        let def = PersistAction { host: 0, action: 2, value: 0x0008, modifier: 0, status: 0 };
        let explicit = PersistAction { status: 1, ..def };
        let empty = PersistAction { host: 0, action: 0, value: 0, modifier: 0, status: 0 };
        assert!(persist_needs_explicit_repair(&def));
        assert!(!persist_needs_explicit_repair(&explicit));
        assert!(!persist_needs_explicit_repair(&empty));

        // 既定状態: 現在 host へ同じ値を fn4 で明示書き込みし、読み戻す。
        let base = ch.mock_sent().len();
        ch.mock_reply(&frame(4, 11, 0x40 | SW_ID, &[]));
        ch.mock_reply(&frame(4, 11, 0x30 | SW_ID, &[0x00, 0x53, 0x00, 0x02, 0x00, 0x08, 0x00, 0x01]));
        let repaired = repair_persist_if_default(&s, 0x0053, def);
        assert_eq!(repaired, explicit);
        let sent = ch.mock_sent();
        assert_eq!(
            &sent[base][..11],
            &[0x11, 4, 11, 0x40 | SW_ID, 0x00, 0x53, 0, 2, 0x00, 0x08, 0]
        );

        // status = 1 / action = 0 は書かない。
        let base = ch.mock_sent().len();
        assert_eq!(repair_persist_if_default(&s, 0x0053, explicit), explicit);
        assert_eq!(repair_persist_if_default(&s, 0x0053, empty), empty);
        assert_eq!(ch.mock_sent().len(), base);

        // 書き込み失敗は非致命で元の値を返す。
        ch.mock_reply(&[0x11, 4, 0xFF, 11, 0x40 | SW_ID, 2]);
        assert_eq!(repair_persist_if_default(&s, 0x0053, def), def);
    }

    #[test]
    fn apply_persist_default_resets_then_explicitly_writes_each_host() {
        let (s, ch) = mock_session(4);
        *s.features.lock().unwrap() = Some(BTreeMap::from([(F_PERSISTENT_REMAPPABLE, 11u8)]));
        let base = ch.mock_sent().len();
        for h in [0u8, 1] {
            // fn5 リセット → fn3 で既定値 (status = 0) → fn4 明示書き込み。
            ch.mock_reply(&frame(4, 11, 0x50 | SW_ID, &[]));
            ch.mock_reply(&frame(4, 11, 0x30 | SW_ID, &[0x00, 0x53, h, 0x02, 0x00, 0x08, 0x00, 0x00]));
            ch.mock_reply(&frame(4, 11, 0x40 | SW_ID, &[]));
        }
        // 最終検証の fn3 (host 0xFF): 明示既定 (status = 1) で一致する。
        ch.mock_reply(&frame(4, 11, 0x30 | SW_ID, &[0x00, 0x53, 0x00, 0x02, 0x00, 0x08, 0x00, 0x01]));
        let got = apply_persist_choice(&s, 0x0053, &[0, 1], 0, None).unwrap();
        assert_eq!(got.status, 1);
        assert!(persist_matches(0x0053, 0, &got));
        let sent = ch.mock_sent();
        let funcs: Vec<u8> = sent[base..].iter().map(|f| f[3]).collect();
        assert_eq!(
            funcs,
            vec![
                0x50 | SW_ID, 0x30 | SW_ID, 0x40 | SW_ID,
                0x50 | SW_ID, 0x30 | SW_ID, 0x40 | SW_ID,
                0x30 | SW_ID,
            ]
        );
        // fn3/fn4 の host は対象 host ごとに切り替わる。
        assert_eq!(sent[base + 1][6], 0);
        assert_eq!(sent[base + 2][6], 0);
        assert_eq!(sent[base + 4][6], 1);
        assert_eq!(sent[base + 5][6], 1);
        assert_eq!(sent[base + 6][6], 0xFF);
    }

    #[test]
    fn load_persist_state_repairs_mouse_default_but_not_keyboard() {
        // マウス: 初期読みで既定状態なら fn4 明示書き込みまで行う。
        let (s, ch) = mock_session(4);
        *s.features.lock().unwrap() = Some(BTreeMap::from([(F_PERSISTENT_REMAPPABLE, 11u8)]));
        ch.mock_reply(&frame(4, 11, SW_ID, &[0x00, 0x23])); // fn0 caps
        ch.mock_reply(&frame(4, 11, 0x10 | SW_ID, &[1, 2])); // fn1 info
        ch.mock_reply(&frame(4, 11, 0x10 | SW_ID, &[1, 2])); // fn1 (cids 内)
        ch.mock_reply(&frame(4, 11, 0x20 | SW_ID, &[0x00, 0x53])); // fn2 cid
        ch.mock_reply(&frame(4, 11, 0x30 | SW_ID, &[0x00, 0x53, 0x00, 0x02, 0x00, 0x08, 0x00, 0x00]));
        ch.mock_reply(&frame(4, 11, 0x40 | SW_ID, &[])); // fn4 修復
        ch.mock_reply(&frame(4, 11, 0x30 | SW_ID, &[0x00, 0x53, 0x00, 0x02, 0x00, 0x08, 0x00, 0x01]));
        let ps = load_persist_state(&s, true).unwrap();
        assert_eq!(ps.actions[&0x0053].status, 1);
        assert!(ch.mock_sent().iter().any(|f| f[2] == 11 && f[3] == (0x40 | SW_ID)));

        // キーボード (is_mouse = false): 同じ既定状態でも書かない。
        let (s2, ch2) = mock_session(1);
        *s2.features.lock().unwrap() = Some(BTreeMap::from([(F_PERSISTENT_REMAPPABLE, 11u8)]));
        ch2.mock_reply(&frame(1, 11, SW_ID, &[0x00, 0x23]));
        ch2.mock_reply(&frame(1, 11, 0x10 | SW_ID, &[1, 2]));
        ch2.mock_reply(&frame(1, 11, 0x10 | SW_ID, &[1, 2]));
        ch2.mock_reply(&frame(1, 11, 0x20 | SW_ID, &[0x00, 0x53]));
        ch2.mock_reply(&frame(1, 11, 0x30 | SW_ID, &[0x00, 0x53, 0x00, 0x02, 0x00, 0x08, 0x00, 0x00]));
        let ps2 = load_persist_state(&s2, false).unwrap();
        assert_eq!(ps2.actions[&0x0053].status, 0);
        assert!(!ch2.mock_sent().iter().any(|f| f[2] == 11 && f[3] == (0x40 | SW_ID)));
    }

    // ---------------------------------------------------------- Feature 2 テスト

    #[test]
    fn disable_key_bit_helpers_preserve_unknown_bits() {
        assert_eq!(disable_key_bit("disable_caps"), Some(0x01));
        assert_eq!(disable_key_bit("disable_num"), Some(0x02));
        assert_eq!(disable_key_bit("disable_scroll"), Some(0x04));
        assert_eq!(disable_key_bit("disable_insert"), Some(0x08));
        assert_eq!(disable_key_bit("disable_win"), Some(0x10));
        assert_eq!(disable_key_bit("unknown"), None);

        // unknown upper bit 0x80 preserved
        assert_eq!(apply_disable_bit(0x81, 0x08, true), 0x89);
        assert_eq!(apply_disable_bit(0x89, 0x08, false), 0x81);
        assert_eq!(apply_disable_bit(0x80, 0x10, true), 0x90);
        assert_eq!(apply_disable_bit(0x9F, 0x01, false), 0x9E);
    }

    #[test]
    fn disable_keys_session_roundtrip() {
        let (s, ch) = mock_session(1);
        *s.features.lock().unwrap() = Some(BTreeMap::from([(F_DISABLE_KEYS, 14u8)]));
        ch.mock_reply(&frame(1, 14, SW_ID, &[0x1F]));
        ch.mock_reply(&frame(1, 14, 0x10 | SW_ID, &[0x00]));
        ch.mock_reply(&frame(1, 14, 0x20 | SW_ID, &[0x08]));
        assert_eq!(s.disable_keys_supported().unwrap(), 0x1F);
        assert_eq!(s.disable_keys().unwrap(), 0x00);
        assert_eq!(s.set_disable_keys(0x08).unwrap(), 0x08);
    }

    // ---------------------------------------------------------- Feature 3 テスト

    #[test]
    fn lock_keys_frame_classification() {
        let idx = Some(13u8);
        assert_eq!(
            lock_keys_frame(&frame(1, 13, 0x00, &[0x05]), 1, idx),
            Some(LockKeys { num: true, caps: false, scroll: true })
        );
        // wrong slot
        assert_eq!(lock_keys_frame(&frame(2, 13, 0x00, &[0x01]), 1, idx), None);
        // wrong feature index
        assert_eq!(lock_keys_frame(&frame(1, 14, 0x00, &[0x01]), 1, idx), None);
        // sw_id != 0
        assert_eq!(lock_keys_frame(&frame(1, 13, SW_ID, &[0x01]), 1, idx), None);
        // function != 0
        assert_eq!(lock_keys_frame(&frame(1, 13, 0x10, &[0x01]), 1, idx), None);
        // short frame
        assert_eq!(lock_keys_frame(&[0x11, 1, 13, 0x00], 1, idx), None);
        // None idx
        assert_eq!(lock_keys_frame(&frame(1, 13, 0x00, &[0x01]), 1, None), None);
    }

    #[test]
    fn lock_keys_session_read() {
        let (s, ch) = mock_session(1);
        *s.features.lock().unwrap() = Some(BTreeMap::from([(F_LOCK_KEY_STATE, 13u8)]));
        ch.mock_reply(&frame(1, 13, SW_ID, &[0x03]));
        assert_eq!(
            s.lock_keys().unwrap(),
            LockKeys { num: true, caps: true, scroll: false }
        );
    }

    // ---------------------------------------------------------- Feature 4 テスト

    #[test]
    fn host_switch_frame_classification() {
        let idx = Some(21u8);
        assert_eq!(
            host_switch_frame(&frame(4, 21, 0x00, &[0, 1]), 4, idx),
            Some((0, 1))
        );
        // from == to ignored
        assert_eq!(host_switch_frame(&frame(4, 21, 0x00, &[1, 1]), 4, idx), None);
        // wrong slot
        assert_eq!(host_switch_frame(&frame(1, 21, 0x00, &[0, 1]), 4, idx), None);
        // wrong feature idx
        assert_eq!(host_switch_frame(&frame(4, 22, 0x00, &[0, 1]), 4, idx), None);
        // sw_id != 0
        assert_eq!(host_switch_frame(&frame(4, 21, SW_ID, &[0, 1]), 4, idx), None);
        // short frame
        assert_eq!(host_switch_frame(&[0x11, 4, 21, 0x00, 0], 4, idx), None);
        // None idx
        assert_eq!(host_switch_frame(&frame(4, 21, 0x00, &[0, 1]), 4, None), None);
        // link loss (0x40) must never trigger host switch
        assert_eq!(host_switch_frame(&[0x10, 4, 0x40, 0, 1, 2], 4, idx), None);
    }

    #[test]
    fn host_slot_paired_and_name_chunks() {
        let (s, ch) = mock_session(1);
        *s.features.lock().unwrap() = Some(BTreeMap::from([
            (F_CHANGE_HOST, 9u8),
            (F_HOSTS_INFO, 10u8),
        ]));
        // status=1 paired
        ch.mock_reply(&frame(1, 10, 0x10 | SW_ID, &[0, 1, 1, 0, 15, 18]));
        assert_eq!(s.host_slot_paired(0).unwrap(), true);
        // status=0 but name_len > 0 treated as paired
        ch.mock_reply(&frame(1, 10, 0x10 | SW_ID, &[1, 0, 1, 0, 5, 18]));
        assert_eq!(s.host_slot_paired(1).unwrap(), true);
        // status=0 and name_len=0 explicitly empty
        ch.mock_reply(&frame(1, 10, 0x10 | SW_ID, &[2, 0, 0, 0, 0, 18]));
        assert_eq!(s.host_slot_paired(2).unwrap(), false);

        // host_name multi-chunk (15 bytes = 14 + 1)
        ch.mock_reply(&frame(1, 10, 0x10 | SW_ID, &[0, 1, 1, 0, 15, 18]));
        ch.mock_reply(&frame(
            1,
            10,
            0x30 | SW_ID,
            &[0, 0, b'D', b'E', b'S', b'K', b'T', b'O', b'P', b'-', b'D', b'2', b'R', b'V', b'K', b'H'],
        ));
        ch.mock_reply(&frame(1, 10, 0x30 | SW_ID, &[0, 14, b'X']));
        assert_eq!(s.host_name(0).as_deref(), Some("DESKTOP-D2RVKHX"));
    }

    #[test]
    fn switch_host_guarded_blocks_unsafe_targets() {
        let (s, ch) = mock_session(1);
        *s.features.lock().unwrap() = Some(BTreeMap::from([
            (F_CHANGE_HOST, 9u8),
            (F_HOSTS_INFO, 10u8),
        ]));
        let base = ch.mock_sent().len();

        // out of range -> error, no fn1 sent
        ch.mock_reply(&frame(1, 9, SW_ID, &[2, 0, 0]));
        assert!(matches!(s.switch_host_guarded(2), Err(HubError::Invalid(_))));
        assert!(ch.mock_sent()[base..].iter().all(|f| f[3] != (0x10 | SW_ID)));

        // same as current -> no-op, no fn1 sent
        let b2 = ch.mock_sent().len();
        ch.mock_reply(&frame(1, 9, SW_ID, &[3, 0, 0]));
        s.switch_host_guarded(0).unwrap();
        assert!(ch.mock_sent()[b2..].iter().all(|f| f[3] != (0x10 | SW_ID)));

        // explicitly empty slot -> error, no fn1 sent
        let b3 = ch.mock_sent().len();
        ch.mock_reply(&frame(1, 9, SW_ID, &[3, 0, 0]));
        ch.mock_reply(&frame(1, 10, 0x10 | SW_ID, &[2, 0, 0, 0, 0, 18]));
        assert!(matches!(s.switch_host_guarded(2), Err(HubError::Invalid(_))));
        assert!(ch.mock_sent()[b3..].iter().all(|f| !(f[2] == 9 && f[3] == (0x10 | SW_ID))));

        // 0x1815 error -> fail closed, no fn1 sent
        let b4 = ch.mock_sent().len();
        ch.mock_reply(&frame(1, 9, SW_ID, &[3, 0, 0]));
        ch.mock_reply(&[0x11, 1, 0xFF, 10, 0x10 | SW_ID, 2]);
        // エラー後の ROOT 照合で index 10 が正しいと確認 → 表は維持。
        ch.mock_reply(&frame(1, 0, SW_ID, &[10]));
        assert!(s.switch_host_guarded(1).is_err());
        assert!(ch.mock_sent()[b4..].iter().all(|f| !(f[2] == 9 && f[3] == (0x10 | SW_ID))));

        // paired slot -> sends fn1 fire-and-forget
        let b5 = ch.mock_sent().len();
        ch.mock_reply(&frame(1, 9, SW_ID, &[3, 0, 0]));
        ch.mock_reply(&frame(1, 10, 0x10 | SW_ID, &[1, 1, 1, 0, 10, 18]));
        s.switch_host_guarded(1).unwrap();
        let sent = ch.mock_sent();
        assert_eq!(&sent[b5 + 2][..5], &[0x11, 1, 9, 0x10 | SW_ID, 1]);
    }
}
