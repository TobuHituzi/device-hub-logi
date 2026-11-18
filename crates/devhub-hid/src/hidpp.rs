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
//! 対応する設定 (汎用 `SettingSpec` で宣言し、UI は自動で出る):
//! - Fn 切替: `0x40A3` (K375S FN INVERSION) / `0x40A0` (FN INVERSION)
//! - ポインタ速度: `0x2205` (POINTER_SPEED、倍率は 256 倍の固定小数点)
//! - 電池: `0x1000` (BATTERY_STATUS)
//!
//! ボタン/キーの割り当て変更 (`0x1B04` REPROG CONTROLS V4) は次フェーズ。

use devhub_core::backend::*;
use devhub_core::model::*;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::transport::Channel;

// ------------------------------------------------------------------ フィーチャー ID

pub const F_ROOT: u16 = 0x0000;
pub const F_FEATURE_SET: u16 = 0x0001;
pub const F_DEVICE_FW_VERSION: u16 = 0x0003;
pub const F_DEVICE_NAME: u16 = 0x0005;
pub const F_BATTERY_STATUS: u16 = 0x1000;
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
}

impl Session {
    pub fn new(ch: Arc<Channel>, slot: u8) -> Self {
        Self {
            ch,
            slot,
            features: Mutex::new(None),
        }
    }

    /// HID++ 要求 1 往復。返り値は応答の params 部分。
    pub fn request(&self, feature_idx: u8, function: u8, params: &[u8]) -> HubResult<Vec<u8>> {
        let func_byte = (function << 4) | SW_ID;
        // [device][feature][func][params 16B] = 19B。先頭に report ID が付いて 20B。
        let mut body = vec![self.slot, feature_idx, func_byte];
        body.extend_from_slice(params);
        body.resize(19, 0);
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
            .ok_or_else(|| HubError::Unsupported("HID++ フィーチャー"))
    }

    /// フィーチャー ID 指定の要求。
    pub fn call(&self, feature: u16, function: u8, params: &[u8]) -> HubResult<Vec<u8>> {
        let idx = self.idx(feature)?;
        self.request(idx, function, params)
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

    /// DEVICE_FW_VERSION (entity 0 = 本体 FW)。"10.0.1234" 形式。
    pub fn firmware(&self) -> HubResult<String> {
        let r = self.call(F_DEVICE_FW_VERSION, 0, &[0])?;
        if r.len() < 6 || r[1] != 0 {
            return Err(HubError::Protocol("FW 情報が取れない".into()));
        }
        let (major, minor) = (r[2], r[3]);
        let build = u16::from_be_bytes([r[4], r[5]]);
        if build > 0 {
            Ok(format!("{major}.{minor}.{build}"))
        } else {
            Ok(format!("{major}.{minor}"))
        }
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

    /// Fn 切替 (true = F キー優先)。
    pub fn fn_swap(&self) -> HubResult<bool> {
        let f = self.fn_feature().ok_or(HubError::Unsupported("Fn 切替"))?;
        let r = self.call(f, 0, &[])?;
        Ok(r.first().copied().unwrap_or(0) != 0)
    }

    pub fn set_fn_swap(&self, on: bool) -> HubResult<()> {
        let f = self.fn_feature().ok_or(HubError::Unsupported("Fn 切替"))?;
        self.call(f, 1, &[on as u8])?;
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
        self.call(F_POINTER_SPEED, 1, &raw.to_be_bytes())?;
        Ok(())
    }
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
    session: Session,
    info: Mutex<DeviceInfo>,
}

pub fn open(dev: hidapi::HidDevice, info: DeviceInfo, slot: u8) -> HubResult<HidppDriver> {
    // HID++ long レポートは report ID + 20B。
    let ch = Arc::new(Channel::open(dev, 21, 21));
    let session = Session::new(ch, slot);
    let drv = HidppDriver {
        session,
        info: Mutex::new(info),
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
    Ok(drv)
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
        caps
    }

    fn read(&self) -> HubResult<DeviceState> {
        let mut settings = BTreeMap::new();
        if let Ok(v) = self.session.fn_swap() {
            settings.insert("fn_swap".to_string(), SettingValue::Bool(v));
        }
        if let Ok(v) = self.session.pointer_speed() {
            settings.insert("pointer_speed".to_string(), SettingValue::Num(v));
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
                "fn_swap" => self.session.set_fn_swap(value.as_bool()),
                "pointer_speed" => self.session.set_pointer_speed(value.as_num()),
                _ => Err(HubError::Unsupported("その設定")),
            },
            _ => Err(HubError::Unsupported("その変更")),
        }
    }

    fn battery(&self) -> HubResult<Battery> {
        self.session.battery()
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
    fn fn_swap_roundtrip() {
        let (s, ch) = mock_session(1);
        s.feature_map().unwrap();
        ch.mock_reply(&frame(1, 3, SW_ID, &[1]));
        assert!(s.fn_swap().unwrap());
        ch.mock_reply(&frame(1, 3, 0x10 | SW_ID, &[0]));
        s.set_fn_swap(false).unwrap();
        let sent = ch.mock_sent();
        let last = sent.last().unwrap();
        // [0x11][slot][feature=3][func=0x17][0]
        assert_eq!(&last[..5], &[0x11, 1, 3, 0x10 | SW_ID, 0]);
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
}
