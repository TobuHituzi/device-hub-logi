//! devhub-hid: 実機との会話層。
//!
//! - `connect()` … hidapi を開いて `RealHub` を返す
//! - `RealHub::scan` … `devhub_core::registry::KNOWN` に一致したインターフェースを
//!   `DeviceInfo` として報告し、ID → HID path を `paths` に記録する
//!   (HID で開けないドライバ種別は `supported: false`)。
//! - `RealHub::driver` … ID から記録済み path を開き、ドライバを作ってキャッシュする。
//!   同じ ID には同じ `Arc` を返す (UI はデバイスごとのワーカー 1 本で呼ぶ)。

use devhub_core::backend::*;
use devhub_core::model::*;
use devhub_core::registry;
use std::collections::HashMap;
use std::ffi::CString;
use std::sync::{Arc, Mutex};

// mousefit 新プロトコル (64B feature report) ドライバ — 観測した全機種 (5219 有線・
// 3854 ドングル) は Windows で feature report を持たないため現状どの機種にも振らない。
// JS バンドル解析に基づく実装として残し、feature report を持つ機種が出たらここを使う。
/// ATK 系ドライバ。診断 example (atkread) からも使うので公開。
#[doc(hidden)]
pub mod atk;
/// Logitech HID++ ドライバ。診断 example (logiprobe) からも使うので公開。
#[doc(hidden)]
pub mod hidpp;
#[doc(hidden)]
pub mod lamzu;
#[allow(dead_code)]
mod mousefit;
mod mousefit8;
/// 生 HID チャネル。診断 example (axraw 等) が直接フレームを投げるために公開。
#[doc(hidden)]
pub mod transport;
mod walkplay;
mod xsyd;

/// 実機バックエンドの入口。HID が開けなければ Err (UI はデモへ落ちる)。
pub fn connect() -> HubResult<Arc<dyn HubBackend>> {
    let api = transport::open()?;
    Ok(Arc::new(RealHub {
        api: Mutex::new(api),
        paths: Mutex::new(HashMap::new()),
        drivers: Mutex::new(HashMap::new()),
        creating: Mutex::new(HashMap::new()),
        names: Mutex::new(HashMap::new()),
        watcher: Mutex::new(None),
        detected: Arc::new(Mutex::new(HashMap::new())),
        hidpp_found: Arc::new(Mutex::new(HashMap::new())),
        hidpp_busy: Arc::new(Mutex::new(std::collections::HashSet::new())),
        hidpp_tried: Arc::new(Mutex::new(HashMap::new())),
    }))
}

/// ドライバ種別ごとの実装が済んでいるか。
fn driver_ready(kind: DriverKind) -> bool {
    match kind {
        DriverKind::Xsyd => true,
        DriverKind::Mousefit => true,
        DriverKind::Walkplay => true,
        DriverKind::Atk => true,
        DriverKind::Lamzu => true,
        DriverKind::Hidpp => true,
        DriverKind::Unsupported => false,
    }
}

pub struct RealHub {
    api: Mutex<hidapi::HidApi>,
    /// `DeviceId.0` → HID path (最後の scan 時点)。
    paths: Mutex<HashMap<String, CString>>,
    /// `DeviceId.0` → ドライバ (オープン済みは使い回す)。
    drivers: Mutex<HashMap<String, Arc<dyn DeviceDriver>>>,
    /// `DeviceId.0` → 生成ロック。同じ ID のドライバ生成を直列化する
    /// (キャッシュ確認と登録が別区間だと並行呼び出しが同じ HID を二重に開く)。
    creating: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// `DeviceId.0` → HID が報告する製品名 (scan 時点で記録)。
    names: Mutex<HashMap<String, String>>,
    /// `DeviceId.0` → ドングル内側機種の確定値 (model, 表示名)。
    /// ドライバが EID で確定した結果を保持し、ドライバ再生成
    /// (切断/invalidate) でも registry 既定へ戻らないようにする。
    detected: Arc<Mutex<HashMap<String, (String, String)>>>,
    /// HID++ レシーバー: ベース ID → プローブで確定した配下デバイスの名札。
    hidpp_found: Arc<Mutex<HashMap<String, Vec<DeviceInfo>>>>,
    /// HID++ レシーバー: プローブ実行中のベース ID。
    hidpp_busy: Arc<Mutex<std::collections::HashSet<String>>>,
    /// HID++ レシーバー: 最後にプローブを試みた時刻 (空振り時の再試行間隔用)。
    hidpp_tried: Arc<Mutex<HashMap<String, std::time::Instant>>>,
    /// `watch` で登録された通知窓口 (ドライバへ渡す)。
    watcher: Mutex<Option<Watcher>>,
}

/// ドライバへ渡すイベント窓口。
type Watcher = Arc<dyn Fn(HubEvent) + Send + Sync>;

impl HubBackend for RealHub {
    fn scan(&self) -> HubResult<Vec<DeviceInfo>> {
        let mut api = self.api.lock().unwrap_or_else(|p| p.into_inner());
        api.refresh_devices()
            .map_err(|e| HubError::Io(e.to_string()))?;
        let mut out: Vec<DeviceInfo> = Vec::new();
        let mut paths = self.paths.lock().unwrap_or_else(|p| p.into_inner());
        let mut names = self.names.lock().unwrap_or_else(|p| p.into_inner());
        let prev_paths = std::mem::take(&mut *paths);
        names.clear();
        let mut hidpp_seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for d in api.device_list() {
            let Some(spec) =
                registry::match_device(d.vendor_id(), d.product_id(), d.usage_page(), d.usage())
            else {
                continue;
            };
            let serial = d
                .serial_number()
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let id = DeviceId(format!(
                "hid:{:04x}:{:04x}:{}",
                d.vendor_id(),
                d.product_id(),
                serial
                    .clone()
                    .unwrap_or_else(|| format!("{:08x}", fxhash(d.path().to_bytes())))
            ));
            if out.iter().any(|o| o.id == id) {
                continue;
            }
            paths.insert(id.0.clone(), d.path().to_owned());
            // 表示名は HID の製品文字列を優先 (無ければ registry の名前)。
            // ただしドングルは受信機自身の名前を名乗るので、registry (ペア機種名) を優先する。
            let name = match spec.transport {
                Transport::Wireless24G | Transport::Bluetooth => spec.name.into(),
                _ => d
                    .product_string()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| spec.name.into()),
            };
            names.insert(id.0.clone(), name.clone());
            if spec.driver == DriverKind::Hidpp {
                // HID++ レシーバーは配下デバイスを個別に出す (scan_hidpp_receiver)。
                hidpp_seen.insert(id.0.clone());
                self.scan_hidpp_receiver(&mut out, &mut paths, &mut names, spec, &id, d.path());
                continue;
            }
            out.push(DeviceInfo {
                id,
                kind: spec.kind,
                name,
                vendor: spec.vendor.into(),
                model: spec.model.into(),
                vid: spec.vid,
                pid: spec.pid,
                transport: spec.transport,
                firmware: None,
                dongle_firmware: None,
                serial,
                driver: spec.driver,
                battery: None,
                supported: driver_ready(spec.driver),
                asleep: false,
                board_id: None,
            });
        }
        // 抜かれた/差し直されたデバイスのキャッシュは死んだハンドル — パスが
        // 前回と一致するものだけ残し、他は捨てて次回 driver() で開き直す。
        self.drivers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|id, _| paths.get(id).is_some() && prev_paths.get(id) == paths.get(id));
        // 見えなくなったレシーバーのプローブ結果は捨てる。
        self.hidpp_found
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|k, _| hidpp_seen.contains(k));
        self.hidpp_tried
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|k, _| hidpp_seen.contains(k));
        Ok(out)
    }

    fn watch(&self, cb: Box<dyn Fn(HubEvent) + Send + Sync>) {
        *self.watcher.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::from(cb));
    }

    fn driver(&self, id: &DeviceId) -> HubResult<Arc<dyn DeviceDriver>> {
        if let Some(d) = self
            .drivers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id.0)
        {
            return Ok(d.clone());
        }
        // 同じ ID の生成を直列化する。別 ID の通信はこのロックを待たない。
        let guard = self
            .creating
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(id.0.clone())
            .or_default()
            .clone();
        let _guard = guard.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(d) = self
            .drivers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id.0)
        {
            return Ok(d.clone());
        }
        let (vid, pid) = parse_id(id).ok_or_else(|| HubError::NotFound(id.clone()))?;
        let spec = known_spec(vid, pid).ok_or_else(|| HubError::NotFound(id.clone()))?;
        // 列挙の更新と生成が重なると、切れた古いパスで開いたドライバを
        // 登録してしまう — 登録前にパス世代を再確認し、変わっていればやり直す。
        for _ in 0..3 {
            let path = self
                .paths
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&id.0)
                .cloned()
                .ok_or_else(|| HubError::NotFound(id.clone()))?;
            let api = self.api.lock().unwrap_or_else(|p| p.into_inner());
            let dev = match api.open_path(&path) {
                Ok(d) => d,
                Err(e) => return Err(HubError::Io(format!("open {}: {e}", spec.name))),
            };
            // HID++ は通知受信用にもう 1 本開く (失敗してもイベントが
            // 届かないだけで、ドライバ自体は使える)。あわせて起床通知
            // 0x41 が来る short コレクション (usage 1) の兄弟も開く。
            let (listener, short_listener) = if spec.driver == DriverKind::Hidpp {
                let long = api.open_path(&path).ok();
                let short = short_sibling_path(&api, spec.vid, spec.pid, &path)
                    .and_then(|p| api.open_path(&p).ok());
                (long, short)
            } else {
                (None, None)
            };
            drop(api);
            let drv = self.make_driver(spec, dev, id, listener, short_listener)?;
            let same = self
                .paths
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&id.0)
                == Some(&path);
            if same {
                self.drivers
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(id.0.clone(), drv.clone());
                return Ok(drv);
            }
            // パスが更新された — 古い接続先で開いたハンドルは捨てて取り直す。
        }
        Err(HubError::Io(
            "デバイスの接続先が変化しています — 再試行してください".into(),
        ))
    }

    fn invalidate(&self, id: &DeviceId) {
        self.drivers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id.0);
    }
}

impl RealHub {
    /// HID++ レシーバー 1 台分の scan 処理。
    ///
    /// プローブ済みなら配下デバイス (スロットごと) を `out` に出し、未プローブなら
    /// レシーバー自体を未対応表示で出しつつ、裏でプローブを 1 回走らせる
    /// (scan は HID を叩かない原則のため、問い合わせは専用スレッドで行う)。
    /// プローブが空振り (全スロット無応答 = 機器がスリープ中) の場合は
    /// 20 秒以上空けて再試行する。
    fn scan_hidpp_receiver(
        &self,
        out: &mut Vec<DeviceInfo>,
        paths: &mut HashMap<String, CString>,
        names: &mut HashMap<String, String>,
        spec: &registry::KnownDevice,
        base_id: &DeviceId,
        path: &std::ffi::CStr,
    ) {
        let found = self
            .hidpp_found
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&base_id.0)
            .cloned();
        if let Some(infos) = &found {
            if !infos.is_empty() {
                for info in infos {
                    paths.insert(info.id.0.clone(), path.to_owned());
                    names.insert(info.id.0.clone(), info.name.clone());
                    out.push(info.clone());
                }
                // 一部だけ見つかっている場合に備え、前回のプローブから 20 秒以上
                // 空いていたら裏で再プローブして結果をマージする
                // (寝ていた機器が後から起きてくるため)。
                let stale = self
                    .hidpp_tried
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&base_id.0)
                    .map(|t| t.elapsed() > std::time::Duration::from_secs(20))
                    .unwrap_or(true);
                let busy = self
                    .hidpp_busy
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .contains(&base_id.0);
                if stale && !busy {
                    self.spawn_hidpp_probe(spec, base_id, path);
                }
                return;
            }
        }
        // プレースホルダ: レシーバー自体 (配下が確定するまで未対応表示)。
        out.push(DeviceInfo {
            id: base_id.clone(),
            kind: DeviceKind::Other,
            name: spec.name.into(),
            vendor: spec.vendor.into(),
            model: spec.model.into(),
            vid: spec.vid,
            pid: spec.pid,
            transport: spec.transport,
            firmware: None,
            dongle_firmware: None,
            serial: None,
            driver: spec.driver,
            battery: None,
            supported: false,
            asleep: false,
            board_id: None,
        });
        // プローブを走らせるか判定 (実行中・直近の空振りは避ける)。
        let now = std::time::Instant::now();
        {
            let busy = self.hidpp_busy.lock().unwrap_or_else(|p| p.into_inner());
            if busy.contains(&base_id.0) {
                return;
            }
        }
        {
            let tried = self.hidpp_tried.lock().unwrap_or_else(|p| p.into_inner());
            if found.is_some() {
                // 空振り済み。20 秒空ける。
                if let Some(t) = tried.get(&base_id.0) {
                    if now.duration_since(*t) < std::time::Duration::from_secs(20) {
                        return;
                    }
                }
            }
        }
        self.spawn_hidpp_probe(spec, base_id, path);
    }

    /// HID++ プローブを裏で 1 回走らせる。結果は既存のキャッシュにスロット単位で
    /// マージする (今回見つからなかったスロットは消さない: 寝ているだけかも
    /// しれないし、ドライバ側が asleep として出す)。
    fn spawn_hidpp_probe(
        &self,
        spec: &registry::KnownDevice,
        base_id: &DeviceId,
        path: &std::ffi::CStr,
    ) {
        self.hidpp_busy
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(base_id.0.clone());
        self.hidpp_tried
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(base_id.0.clone(), std::time::Instant::now());
        let found_map = self.hidpp_found.clone();
        let busy_set = self.hidpp_busy.clone();
        let watcher = self
            .watcher
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let base = base_id.0.clone();
        let path_owned = path.to_owned();
        let (vid, pid) = (spec.vid, spec.pid);
        std::thread::spawn(move || {
            let mut infos: Vec<DeviceInfo> = Vec::new();
            if let Ok(api) = hidapi::HidApi::new() {
                if let Ok(dev) = api.open_path(&path_owned) {
                    let ch = Arc::new(transport::Channel::open(dev, 20, 20));
                    let to_info = |p: hidpp::ProbedDevice| DeviceInfo {
                        id: DeviceId(format!("{base}#s{}", p.slot)),
                        kind: p.kind,
                        name: p.name.clone(),
                        vendor: "Logitech".into(),
                        model: slugify(&p.name),
                        vid,
                        pid,
                        transport: Transport::Wireless24G,
                        firmware: p.firmware,
                        dongle_firmware: None,
                        serial: None,
                        driver: DriverKind::Hidpp,
                        battery: p.battery,
                        supported: true,
                        asleep: false,
                        board_id: None,
                    };
                    // 1 巡目で無応答だったスロットは、機器が通信で目覚めることが
                    // あるので、もう 1 巡だけ探り直す。
                    let mut missed: Vec<u8> = Vec::new();
                    for slot in 1..=6u8 {
                        match hidpp::probe_slot(&ch, slot) {
                            Some(p) => infos.push(to_info(p)),
                            None => missed.push(slot),
                        }
                    }
                    for slot in missed {
                        if let Some(p) = hidpp::probe_slot(&ch, slot) {
                            infos.push(to_info(p));
                        }
                    }
                }
            }
            {
                let mut fm = found_map.lock().unwrap_or_else(|p| p.into_inner());
                let entry = fm.entry(base.clone()).or_default();
                for info in infos {
                    if let Some(old) = entry.iter_mut().find(|i| i.id == info.id) {
                        *old = info;
                    } else {
                        entry.push(info);
                    }
                }
            }
            busy_set
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&base);
            if let Some(cb) = watcher {
                cb(HubEvent::DevicesChanged);
            }
        });
    }

    /// ドライバ 1 回分の生成 (info/detected/events 解決 + registry 分岐)。
    /// 登録は呼び出し側がパス世代の再確認後に行う。
    fn make_driver(
        &self,
        spec: &registry::KnownDevice,
        dev: hidapi::HidDevice,
        id: &DeviceId,
        listener: Option<hidapi::HidDevice>,
        short_listener: Option<hidapi::HidDevice>,
    ) -> HubResult<Arc<dyn DeviceDriver>> {
        let name = self
            .names
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id.0)
            .cloned()
            .unwrap_or_else(|| spec.name.into());
        let mut info = DeviceInfo {
            id: id.clone(),
            kind: spec.kind,
            name,
            vendor: spec.vendor.into(),
            model: spec.model.into(),
            vid: spec.vid,
            pid: spec.pid,
            transport: spec.transport,
            firmware: None,
            dongle_firmware: None,
            serial: None,
            driver: spec.driver,
            battery: None,
            supported: true,
            asleep: false,
            board_id: None,
        };
        // ドングルの内側機種が確定済みなら復元 (再生成でも正しい caps で開く)。
        if let Some((m, n)) = self
            .detected
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id.0)
        {
            info.model = m.clone();
            info.name = n.clone();
        }
        let events = self
            .watcher
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let drv: Arc<dyn DeviceDriver> = match spec.driver {
            // mouse.fit 機種はドングル経由だけでなく有線 (5219 実機) でも
            // feature report を持たない → 全機種 report-8/EEPROM 経路。
            // 新プロトコル (64B feature report) のドライバは mousefit.rs に残してある。
            DriverKind::Mousefit => {
                Arc::new(mousefit8::open(dev, info, events, self.detected.clone())?)
            }
            DriverKind::Xsyd => Arc::new(xsyd::open(dev, info)?),
            DriverKind::Walkplay => Arc::new(walkplay::open(dev, info)?),
            DriverKind::Atk => Arc::new(atk::open(dev, info, events)?),
            DriverKind::Lamzu => Arc::new(lamzu::open(dev, info, events)?),
            DriverKind::Hidpp => {
                let slot = parse_slot(id).ok_or_else(|| HubError::NotFound(id.clone()))?;
                // プローブ済みの名札 (種別・名前・FW) があればそちらを使う。
                if let Some(pi) = self
                    .hidpp_found
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .values()
                    .flat_map(|v| v.iter())
                    .find(|i| i.id == *id)
                    .cloned()
                {
                    info = pi;
                }
                // 起床通知の即時復元が済んだら HubEvent::Woke で知らせ、
                // ストア側が非同期に全読み直しする。
                let on_woke = events.clone().map(|ev| {
                    let wid = id.clone();
                    Arc::new(move || ev(HubEvent::Woke(wid.clone())))
                        as Arc<dyn Fn() + Send + Sync>
                });
                let callbacks = hidpp::HidppCallbacks {
                    on_lock_keys: events.clone().map(|ev| {
                        let lid = id.clone();
                        Arc::new(move |keys| ev(HubEvent::LockKeys(lid.clone(), keys)))
                            as Arc<dyn Fn(LockKeys) + Send + Sync>
                    }),
                    on_host_switch: events.map(|ev| {
                        let hid = id.clone();
                        Arc::new(move |from, to| {
                            ev(HubEvent::HostSwitchRequested {
                                id: hid.clone(),
                                from,
                                to,
                            })
                        }) as Arc<dyn Fn(u8, u8) + Send + Sync>
                    }),
                };
                Arc::new(hidpp::open(
                    dev,
                    info,
                    slot,
                    listener,
                    short_listener,
                    on_woke,
                    callbacks,
                )?)
            }
            DriverKind::Unsupported => {
                return Err(HubError::NotImplemented("このデバイスのドライバ"))
            }
        };
        Ok(drv)
    }
}

/// `hid:<vid>:<pid>:<serial>` → (vid, pid)。
fn parse_id(id: &DeviceId) -> Option<(u16, u16)> {
    let mut it = id.0.split(':');
    if it.next()? != "hid" {
        return None;
    }
    let vid = u16::from_str_radix(it.next()?, 16).ok()?;
    let pid = u16::from_str_radix(it.next()?, 16).ok()?;
    Some((vid, pid))
}

/// `hid:<vid>:<pid>:<serial>#s<slot>` → HID++ のスロット番号。
fn parse_slot(id: &DeviceId) -> Option<u8> {
    id.0.rsplit_once("#s").and_then(|(_, s)| s.parse().ok())
}

/// 表示名 → model 用スラッグ ("ERGO K860" → "ergo-k860")。
fn slugify(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while s.contains("--") {
        s = s.replace("--", "-");
    }
    let s = s.trim_matches('-');
    if s.is_empty() {
        "logi-device".into()
    } else {
        s.to_string()
    }
}

/// VID/PID → registry エントリ (usage 条件は scan 時点で満たした前提)。
fn known_spec(vid: u16, pid: u16) -> Option<&'static registry::KnownDevice> {
    registry::KNOWN
        .iter()
        .find(|k| k.vid == vid && k.pid == pid && k.vid != 0xFFFF)
}

/// HID path の正規化: コレクション番号 (col01/col02) を落として、
/// 同一インターフェースの short/long 兄弟か比べられる形にする。
fn normalize_hid_path(p: &str) -> String {
    p.to_ascii_lowercase()
        .replace("col01", "col")
        .replace("col02", "col")
}

/// HID++ レシーバーの short コレクション (usage_page 0xFF00, usage 1) の
/// パス。起床通知 0x41 はこちらに来る。同一レシーバーの兄弟
/// (正規化パス一致) を優先し、候補が 1 つだけならそれを使う。
/// 同型レシーバーが複数あって特定できない場合は開かない
/// (別レシーバーの起床で誤って書き戻さないため)。
fn short_sibling_path(
    api: &hidapi::HidApi,
    vid: u16,
    pid: u16,
    long_path: &std::ffi::CStr,
) -> Option<CString> {
    let long_norm = normalize_hid_path(&long_path.to_string_lossy());
    let mut candidates: Vec<CString> = api
        .device_list()
        .filter(|d| {
            d.vendor_id() == vid
                && d.product_id() == pid
                && d.usage_page() == 0xFF00
                && d.usage() == 0x0001
        })
        .map(|d| d.path().to_owned())
        .collect();
    if let Some(p) = candidates
        .iter()
        .find(|p| normalize_hid_path(&p.to_string_lossy()) == long_norm)
    {
        return Some(p.clone());
    }
    if candidates.len() == 1 {
        return candidates.pop();
    }
    None
}

/// パス文字列の安定ハッシュ (シリアルが無いデバイスの ID 用)。
fn fxhash(b: &[u8]) -> u32 {
    let mut h: u32 = 0x811c9dc5;
    for x in b {
        h ^= *x as u32;
        h = h.wrapping_mul(0x01000193);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::normalize_hid_path;

    #[test]
    fn normalize_hid_path_matches_siblings() {
        // Windows の HID path 例: 同一 MI の Col01/Col02 は正規化で一致する。
        let col01 = r"\\?\hid#vid_046d&pid_c52b&mi_02&col01#7&1234&0&0000#{4d1e55b2}";
        let col02 = r"\\?\hid#vid_046d&pid_c52b&mi_02&col02#7&1234&0&0001#{4d1e55b2}";
        // 末尾のインスタンス番号まで違う場合は一致しない (別個体扱い)。
        assert_ne!(normalize_hid_path(col01), normalize_hid_path(col02));
        let col02_same = r"\\?\hid#vid_046d&pid_c52b&mi_02&col02#7&1234&0&0000#{4d1e55b2}";
        assert_eq!(normalize_hid_path(col01), normalize_hid_path(col02_same));
        // 大文字小文字は無視する。
        assert_eq!(
            normalize_hid_path(r"HID#VID_046D&COL01"),
            normalize_hid_path(r"hid#vid_046d&col02")
        );
    }
}
