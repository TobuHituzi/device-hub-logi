//! UI ↔ バックエンドの橋。
//!
//! - デバイスごとに**専用のワーカースレッド**を 1 本持つ。HID の往復は全部そこで行い、
//!   UI スレッドは絶対にブロックしない。
//! - 変更は**楽観的**: UI の状態を即座に書き換えてから `Change` をワーカーへ送る。
//!   ワーカーは連続した変更のうち、後の値で完全に置き換わるものを間引く (ドラッグ対策)。
//!   失敗したらトーストを出して `read` で実機の値に戻す。
//! - 結果は futures の channel で UI へ戻る (アイドル時は一切起きない)。

use crate::rawinput;
use devhub_core::*;
use futures::channel::mpsc::UnboundedSender;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const SCAN_EVERY: Duration = Duration::from_secs(2);
pub const BATTERY_EVERY: Duration = Duration::from_secs(60);

/// ワーカー → UI。
pub enum Msg {
    /// 列挙結果。`gen` は発行時の世代 — それより古い結果は捨てる。
    Scanned {
        gen: u64,
        res: Result<Vec<DeviceInfo>, String>,
    },
    Opened {
        id: DeviceId,
        info: DeviceInfo,
        caps: Box<Capabilities>,
        /// スリープ復帰で開き直した場合は true (初回オープンでは false)。
        /// 復帰時は揮発性設定 (ポインタ速度など) が既定に戻っているため、
        /// ストア側で前回状態の復元をもう一度行う合図になる。
        woke: bool,
    },
    OpenFailed {
        id: DeviceId,
        err: String,
    },
    /// `gen` はその読み込みを発行した時点の `submit_seq` — これより
    /// 後に投入した未確定の変更を確定状態へ重ねる。世代を応答に持たせる
    /// ことで、別の読み込みに遅れて届いた古い応答でも正しく重ねられる。
    State {
        id: DeviceId,
        gen: u64,
        state: Box<DeviceState>,
    },
    ReadFailed {
        id: DeviceId,
        err: String,
    },
    Applied {
        id: DeviceId,
        err: Option<String>,
    },
    /// 構成切替ジョブの結果 (切替+全読み直しの成否)。
    ProfileSwitched {
        id: DeviceId,
        err: Option<String>,
    },
    /// ライブ測定がデバイス側の失敗で止まった (UI の travel_on を戻す)。
    TravelStopped {
        id: DeviceId,
    },
    ActionDone {
        id: DeviceId,
        label: String,
        result: Result<ActionOutcome, String>,
    },
    Battery {
        id: DeviceId,
        battery: Battery,
    },
    /// ワーカーがポーリングで読んだロックキー状態 (通知を取りこぼした場合の保険)。
    LockKeys {
        id: DeviceId,
        locks: LockKeys,
    },
    /// ワーカーが検知した info の変化 (スリープ入り/復帰など)。
    /// バックエンド発の `HubEvent::Info` と同じ処理をする。
    Info {
        id: DeviceId,
        info: Box<DeviceInfo>,
    },
    Travel {
        id: DeviceId,
        depths: Vec<f32>,
        /// 生データ (`live_axis` 対応ドライバのみ、非対応では空)。
        axis: Vec<devhub_core::AxisSample>,
    },
    /// マウス磁気ボタンの押下深さ (`MouseCaps::live_buttons` と同じ並び)。
    Buttons {
        id: DeviceId,
        buttons: Vec<ButtonDepth>,
    },
    /// ファームウェア更新の確認結果 (失敗は Err で静かに捨てる)。
    FwResult {
        id: DeviceId,
        res: Result<devhub_update::UpdateStatus, String>,
    },
    /// 軸名の取得結果 (ベンダー軸 ID → 名称)。失敗は捨てる。
    AxisNames {
        id: DeviceId,
        names: std::collections::BTreeMap<u16, String>,
    },
    /// 実測レポートレート (Raw Input)。
    PollRate {
        id: DeviceId,
        stats: Option<rawinput::PollStats>,
    },
    /// DirectDrive 送信結果。Err のとき UI は実機プレビューを止めてトーストを出す。
    DirectDrive {
        id: DeviceId,
        err: Option<String>,
    },
    /// 停止要求は通ったが、本体の点灯を復元できなかった。
    DdStopFailed {
        id: DeviceId,
        err: String,
    },
    /// ライブ点灯色の読み戻し結果 (キー index → 実際に光っている色)。
    /// ライティング画面表示中だけワーカーが ~6Hz で送る。非対応では来ない。
    LiveLight {
        id: DeviceId,
        colors: std::collections::BTreeMap<usize, devhub_core::Rgb>,
    },
    Event(HubEvent),
    /// 揮発性設定だけの定期読み取り結果 (定期修復用)。
    VolatileState {
        id: DeviceId,
        state: Box<DeviceState>,
    },
}

enum Job {
    Open,
    /// 全設定の読み込み — `gen` は発行時の submit_seq (応答の世代に使う)。
    Read { gen: u64 },
    Apply(Change),
    /// 構成 (オンボードプロファイル) 切替 — 切替後に全設定を読み直す。
    /// `gen` は発行時の submit_seq (内部の読み直しの世代)。
    Profile { profile: u8, gen: u64 },
    Action {
        id: String,
        label: String,
        file: Option<PathBuf>,
    },
    Battery,
    Travel(bool),
    /// 実測レポートレートを 1 回取る。
    PollRate,
    /// DirectDrive フレーム 1 枚送信 (キー index → 色、ドライバが LED セルへ展開)。
    DirectDrive {
        cells: std::collections::BTreeMap<usize, devhub_core::Rgb>,
    },
    /// DirectDrive を抜けてファーム側点灯に戻す。
    DdStop,
    /// ライブ点灯色ポーリングの ON/OFF (ライティング画面表示中のみ ON)。
    LiveLight(bool),
    /// 起床通知で起きたことをワーカーへ伝える (asleep 遷移状態の同期。
    /// 次回ポーリングで二重に「復帰」扱いしないため)。
    MarkAwake,
    /// 揮発性設定 (ポインタ速度・非既定の割り当て) だけを読む定期修復。
    VolatileRead { ids: Vec<String> },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Opening,
    Ready,
    Failed(String),
}

/// 開いているデバイス 1 台。
pub struct Session {
    pub id: DeviceId,
    pub info: DeviceInfo,
    pub caps: Option<Capabilities>,
    pub state: Option<DeviceState>,
    pub status: Status,
    /// 書き込み待ちの変更数 (ヘッダの同期インジケーター)。
    pub pending: usize,
    /// 構成切替+全読み直しの最中 — 構成内の編集は受け付けない。
    pub switching_profile: bool,
    /// 直近の構成切替が失敗した (app が拾って保留中の復元を破棄する)。
    pub switch_failed: bool,
    /// ワーカーへ投入したジョブの通し番号 (読み込み世代の判定に使う)。
    submit_seq: u64,
    /// 最後に投げた読み込み (Read/Open/Profile) の時点の `submit_seq`。
    /// これより後に投入した未確定の変更は `Msg::State` 着信時に重ねる。
    read_seq: u64,
    /// ワーカーへ送った未確定の変更 (FIFO, `Applied` で先頭から確定していく)。
    pending_changes: VecDeque<(u64, Change)>,
    /// 実行中の操作 (ラベル)。
    pub running: Option<String>,
    /// ストロークテストの深さ (mm)。
    pub travel: Vec<f32>,
    /// ストローク計測の生データ (ADC・状態)。非対応ドライバでは空。
    pub axis: Vec<devhub_core::AxisSample>,
    /// このセッションで観測した最大深さ (mm)。バーの正規化に使う
    /// (公称全ストロークより実測底が浅いため)。
    pub travel_max: f32,
    pub travel_on: bool,
    /// ライティングの「実機でプレビュー」中か (DirectDrive フレームを流す)。
    pub dd_on: bool,
    /// ライティング画面を表示中 — ワーカーが [5,3] で実機の点灯色をポーリングする。
    live_lit: bool,
    /// 最新のライブ点灯色 (キー index → 色)。空 = 未取得/非対応。
    pub live_rgb: std::collections::BTreeMap<usize, devhub_core::Rgb>,
    /// マウス磁気ボタンの押下深さ (`live_buttons`)。
    pub buttons: Vec<ButtonDepth>,
    /// 長い操作の進捗 (ラベル, 0..1)。
    pub progress: Option<(String, Option<f32>)>,
    /// バッテリー低下を通知済みか。
    pub low_battery_warned: bool,
    /// ユーザー起点の読み込み — 完了したらトーストを出す (裏の prefetch では出さない)。
    pub read_notify: bool,
    /// 前回の状態の復元をこのセッションで実施済みか (起動ごとに 1 回だけ)。
    pub restored: bool,
    /// スリープ復帰で開き直した直後の読み込みか。復帰時の復元は揮発性・
    /// アプリ側の項目だけに絞るための印 (消費したら下ろす)。
    pub wake_restore: bool,
    /// 実測の input report レート。Raw Input で計測、UI が定期的に取得。
    /// 平均 Hz・区間レート・ピーク・間隔統計・移動量上限を含む (docs/POLLING_RATE.md)。
    pub poll: Option<rawinput::PollStats>,
    /// 直近の修復の試行 (時刻, 変更列)。同じ修復の連打を防ぐ。
    repair_last: Option<(Instant, Vec<Change>)>,
    /// 書き込み失敗が連続した回数 (修復バックオフ用。復元差分が空の健全な読みで 0 に戻す)。
    repair_fail_streak: u32,
    /// 直近に表示した書き込み失敗トースト (文面, 時刻)。
    last_error_toast: Option<(String, Instant)>,
    /// 直近に失敗後に読み込みを投げた時刻。
    last_error_read: Option<Instant>,
    tx: Sender<Job>,
}

impl Session {
    pub fn ready(&self) -> bool {
        self.status == Status::Ready && self.caps.is_some() && self.state.is_some()
    }
}

pub struct Hub {
    pub backend: Arc<dyn HubBackend>,
    pub demo: bool,
    pub devices: Vec<DeviceInfo>,
    pub sessions: HashMap<DeviceId, Session>,
    /// 初回の scan が返ったか。
    pub scanned: bool,
    /// 列挙の世代 — 発行ごとに増え、古い結果は捨てる (バックエンド切替対策)。
    scan_gen: u64,
    /// ファームウェア更新の最新の確認結果 (DeviceId ごと)。UI のバッジ/カード用。
    pub fw_status: HashMap<DeviceId, devhub_update::UpdateStatus>,
    /// 永続した指紋・最終確認時刻・dismiss (`%APPDATA%\DeviceHub\firmware.json`)。
    pub fw: crate::fwstate::FwState,
    /// 自動確認するか (prefs)。false なら check_firmware は何もしない。
    pub fw_enabled: bool,
    /// Windows 通知にも出すか (prefs)。
    pub fw_native: bool,
    /// 起動時に前回の状態を復元するか (prefs)。
    pub restore_last: bool,
    /// マウスの接続先切替にキーボードを連動させるか (prefs)。
    pub host_follow: bool,
    /// ロックキー状態の最新値 (DeviceId ごと)。
    pub lock_keys: HashMap<DeviceId, LockKeys>,
    /// 「今すぐ確認」で飛ばしたチェック — 結果を必ずトーストで報告する。
    fw_pending: HashSet<DeviceId>,
    out: UnboundedSender<Msg>,
    scanning: Arc<AtomicBool>,
    /// poll_wake の呼び出し回数 (定期修復の間引き用)。
    poll_ticks: u32,
}

/// 実機バックエンドを開く。`DEVHUB_DEMO=1` か、実機が開けなければデモ。
pub fn connect_backend() -> (Arc<dyn HubBackend>, bool) {
    let force_demo = std::env::var_os("DEVHUB_DEMO").is_some();
    if !force_demo {
        match devhub_hid::connect() {
            Ok(b) => return (b, false),
            Err(e) => eprintln!("[devhub] HID を開けませんでした ({e}) — デモで起動します"),
        }
    }
    (Arc::new(devhub_core::demo::DemoHub::new()), true)
}

impl Hub {
    pub fn new(backend: Arc<dyn HubBackend>, out: UnboundedSender<Msg>) -> Self {
        let demo = backend.is_demo();
        let tx = out.clone();
        backend.watch(Box::new(move |ev| {
            let _ = tx.unbounded_send(Msg::Event(ev));
        }));
        Self {
            backend,
            demo,
            devices: vec![],
            sessions: HashMap::new(),
            scanned: false,
            scan_gen: 0,
            fw_status: HashMap::new(),
            fw: crate::fwstate::FwState::load(),
            fw_enabled: true,
            fw_native: false,
            restore_last: false,
            host_follow: false,
            lock_keys: HashMap::new(),
            fw_pending: HashSet::new(),
            out,
            scanning: Arc::new(AtomicBool::new(false)),
            poll_ticks: 0,
        }
    }

    /// 実機が 1 台も無いとき、デモに切り替える (設定画面のボタン)。
    pub fn switch_backend(&mut self, backend: Arc<dyn HubBackend>) {
        self.sessions.clear();
        self.devices.clear();
        self.lock_keys.clear();
        self.demo = backend.is_demo();
        self.backend = backend;
        self.scanned = false;
        let tx = self.out.clone();
        self.backend.watch(Box::new(move |ev| {
            let _ = tx.unbounded_send(Msg::Event(ev));
        }));
        self.scan();
    }

    /// 裏スレッドで列挙する (多重起動しない)。
    pub fn scan(&mut self) {
        if self.scanning.swap(true, Ordering::AcqRel) {
            return;
        }
        self.scan_gen += 1;
        let gen = self.scan_gen;
        let b = self.backend.clone();
        let out = self.out.clone();
        let flag = self.scanning.clone();
        std::thread::spawn(move || {
            let r = b.scan().map_err(|e| e.to_string());
            flag.store(false, Ordering::Release);
            let _ = out.unbounded_send(Msg::Scanned { gen, res: r });
        });
    }

    pub fn session(&self, id: &DeviceId) -> Option<&Session> {
        self.sessions.get(id)
    }

    pub fn session_mut(&mut self, id: &DeviceId) -> Option<&mut Session> {
        self.sessions.get_mut(id)
    }

    /// セッションを開く (既に開いていれば何もしない)。
    /// `notify` = ユーザーが画面を見ている (読み込み完了をトーストで知らせる)。
    pub fn open(&mut self, id: &DeviceId, notify: bool) {
        if let Some(s) = self.sessions.get_mut(id) {
            if notify && !s.ready() {
                s.read_notify = true;
            }
            return;
        }
        let Some(info) = self.devices.iter().find(|d| d.id == *id).cloned() else {
            return;
        };
        let (tx, rx) = mpsc::channel::<Job>();
        let backend = self.backend.clone();
        let out = self.out.clone();
        let did = id.clone();
        std::thread::Builder::new()
            .name(format!("devhub-{}", info.name))
            .spawn(move || worker(backend, did, rx, out))
            .ok();
        let supported = info.supported;
        let _ = tx.send(Job::Open);
        self.sessions.insert(
            id.clone(),
            Session {
                id: id.clone(),
                info,
                caps: None,
                state: None,
                status: if supported {
                    Status::Opening
                } else {
                    Status::Failed("このデバイスのドライバはまだ実装されていません".into())
                },
                pending: 0,
                running: None,
                travel: vec![],
                axis: vec![],
                travel_max: 0.0,
                travel_on: false,
                dd_on: false,
                live_lit: false,
                live_rgb: Default::default(),
                buttons: vec![],
                progress: None,
                low_battery_warned: false,
                read_notify: notify,
                restored: false,
                wake_restore: false,
                switching_profile: false,
                switch_failed: false,
                submit_seq: 0,
                read_seq: 0,
                pending_changes: VecDeque::new(),
                poll: None,
                repair_last: None,
                repair_fail_streak: 0,
                last_error_toast: None,
                last_error_read: None,
                tx,
            },
        );
    }

    /// 変更を UI に即反映し、ワーカーへ送る。
    pub fn apply(&mut self, id: &DeviceId, change: Change) {
        let Some(s) = self.sessions.get_mut(id) else {
            return;
        };
        // 構成切替+再読の最中は編集を受け付けない (UI 側でもガードする)。
        if s.switching_profile {
            return;
        }
        if let Change::Profile(p) = change {
            // 構成切替は専用ジョブ — 切替と全読み直しが終わるまで状態を変えない。
            let ok = s
                .caps
                .as_ref()
                .and_then(|c| c.profiles.as_ref())
                .is_some_and(|pc| pc.count > 1 && p < pc.count);
            if !ok {
                return;
            }
            s.switching_profile = true;
            s.switch_failed = false;
            if s.tx.send(Job::Profile {
                profile: p,
                gen: s.submit_seq,
            })
            .is_ok()
            {
                // 切替ジョブは内部で全読み直しする — ここまでの変更は読み直しに含まれる。
                s.read_seq = s.submit_seq;
                s.pending += 1;
            } else {
                s.switching_profile = false;
            }
            return;
        }
        if let Some(st) = s.state.as_mut() {
            apply_local(st, &change);
        }
        if s.tx.send(Job::Apply(change.clone())).is_ok() {
            s.submit_seq += 1;
            s.pending_changes.push_back((s.submit_seq, change));
            s.pending += 1;
        }
    }

    /// ユーザーが「再読み込み」を押した — 完了トーストを出す。
    pub fn reload(&mut self, id: &DeviceId) {
        self.reload_inner(id, true);
    }

    /// デバイスの最新ロックキー状態を返す。
    pub fn lock_keys(&self, id: &DeviceId) -> Option<LockKeys> {
        self.lock_keys.get(id).copied()
    }

    /// 全セッションへ DirectDrive 停止を送る (アプリ終了時 — 実機が
    /// 最後のフレームのまま固まらないように)。
    pub fn dd_stop_all(&self) {
        for s in self.sessions.values() {
            let _ = s.tx.send(Job::DdStop);
        }
    }

    /// 本体側の変更通知など裏の読み直し (`notify=false` = トーストなし)。
    fn reload_inner(&mut self, id: &DeviceId, notify: bool) {
        if let Some(s) = self.sessions.get_mut(id) {
            s.read_notify = notify;
            if matches!(s.status, Status::Failed(_)) {
                s.status = Status::Opening;
                send_open(s);
            } else {
                send_read(s);
            }
        }
    }

    pub fn run_action(&mut self, id: &DeviceId, action: &str, label: &str, file: Option<PathBuf>) {
        if let Some(s) = self.sessions.get_mut(id) {
            s.running = Some(label.to_string());
            let _ = s.tx.send(Job::Action {
                id: action.into(),
                label: label.into(),
                file,
            });
        }
    }

    /// 実測レポートレートを 1 回取る (UI の定期ポーリング用)。
    pub fn poll_rate(&self, id: &DeviceId) {
        if let Some(s) = self.sessions.get(id) {
            let _ = s.tx.send(Job::PollRate);
        }
    }

    pub fn poll_battery(&self) {
        for s in self.sessions.values() {
            let has_battery = s.caps.as_ref().is_some_and(|c| c.battery);
            if s.ready() && (has_battery || s.info.battery.is_some()) {
                let _ = s.tx.send(Job::Battery);
            }
        }
    }

    /// HID++ 専用の起床検知ポーリング (電池ポーリングより高頻度)。
    /// HID++ は info() の応答可否で asleep が分かり、復帰を検知したら
    /// ワーカーが開き直し＋前回状態の復元を行う。電池残量の更新も兼ねる。
    ///
    /// あわせて検知に依存しない定期修復を行う: 3 回に 1 回 (約 6 秒ごと)
    /// 揮発性設定 (ポインタ速度・非既定のボタン割り当て) だけを読み、
    /// 前回状態と違えば書き戻す。起床通知・asleep 遷移・PC 復帰イベントの
    /// どれを取りこぼしても (短時間の接続先切替、復帰時点で既に起きて
    /// いる、書き込み失敗でドライバを失った等)、数秒で全体が戻る。
    pub fn poll_wake(&mut self) {
        self.poll_ticks = self.poll_ticks.wrapping_add(1);
        let repair_tick = self.poll_ticks.is_multiple_of(3);
        for s in self.sessions.values() {
            if s.ready() && s.info.driver == DriverKind::Hidpp {
                let _ = s.tx.send(Job::Battery);
                if repair_tick && self.restore_last && !s.info.asleep {
                    if let Some(saved) = crate::laststate::load(&s.info.model) {
                        let ids = volatile_check_ids(&saved);
                        if !ids.is_empty() {
                            let _ = s.tx.send(Job::VolatileRead { ids });
                        }
                    }
                }
            }
        }
    }

    /// PC スリープ復帰時の強制復元。復帰時点でデバイスが既に起きていると
    /// asleep 遷移が起きず、起床通知も来ないことがあるため、遷移検知に
    /// 頼らず全 HID++ セッションで揮発性設定の復元をやり直す。
    pub fn resume_repair(&mut self) {
        let ids: Vec<DeviceId> = self
            .sessions
            .values()
            .filter(|s| s.ready() && s.info.driver == DriverKind::Hidpp)
            .map(|s| s.id.clone())
            .collect();
        if !ids.is_empty() {
            diag_log(&format!("resume_repair: {} device(s)", ids.len()));
        }
        for id in ids {
            if let Some(s) = self.sessions.get_mut(&id) {
                s.info.asleep = false;
                s.restored = false;
                s.wake_restore = true;
                let _ = s.tx.send(Job::MarkAwake);
            }
            if let Some(d) = self.devices.iter_mut().find(|d| d.id == id) {
                d.asleep = false;
            }
            self.reload_inner(&id, false);
        }
    }

    pub fn set_travel(&mut self, id: &DeviceId, on: bool) {
        if let Some(s) = self.sessions.get_mut(id) {
            if s.travel_on != on {
                s.travel_on = on;
                if !on {
                    s.travel.clear();
                    s.axis.clear();
                    s.buttons.clear();
                }
                let _ = s.tx.send(Job::Travel(on));
            }
        }
    }

    /// ライティング「実機でプレビュー」の ON/OFF。OFF で DdStop を送って
    /// ファーム側のアニメーションに戻す。
    pub fn set_dd(&mut self, id: &DeviceId, on: bool) {
        if let Some(s) = self.sessions.get_mut(id) {
            if s.dd_on != on {
                s.dd_on = on;
                if !on {
                    let _ = s.tx.send(Job::DdStop);
                }
            }
        }
    }

    /// ライブ点灯色ポーリング: `id` のセッションだけ ON、他は全部 OFF。
    /// `None` で全停止。ライティング画面を出ている間だけ UI が呼ぶ。
    pub fn live_light(&mut self, id: Option<&DeviceId>) {
        for s in self.sessions.values_mut() {
            // caps に live_readback があるエリアが無いデバイスには送らない
            // (非対応ドライバは即 Unsupported を返すが、caps だけ見る原則に揃える)。
            let supported = s
                .caps
                .as_ref()
                .is_some_and(|c| c.lighting.iter().any(|a| a.live_readback));
            let on = Some(&s.id) == id && supported;
            if s.live_lit != on {
                s.live_lit = on;
                if !on {
                    s.live_rgb.clear();
                }
                let _ = s.tx.send(Job::LiveLight(on));
            }
        }
    }

    /// DirectDrive フレーム 1 枚をワーカーへ送る (dd_on 中のみ)。
    /// ワーカーは連続したフレームを間引く。
    pub fn dd_frame(
        &self,
        id: &DeviceId,
        cells: std::collections::BTreeMap<usize, devhub_core::Rgb>,
    ) {
        if let Some(s) = self.sessions.get(id) {
            if s.dd_on && !s.switching_profile && s.ready() {
                let _ = s.tx.send(Job::DirectDrive { cells });
            }
        }
    }

    /// firmware.json のキー — 機種でまとめる (同じ機種が複数台でも 1 件)。
    fn fw_key(info: &DeviceInfo) -> String {
        if info.model.is_empty() {
            info.id.0.clone()
        } else {
            info.model.clone()
        }
    }

    /// 配布元を 1 台分確認する (HTTP は専用スレッド — UI/HID ワーカーは止めない)。
    /// `force` = 「今すぐ確認」で 24h の間引きを飛ばす。確認を飛ばしたなら true。
    pub fn check_firmware(&mut self, id: &DeviceId, force: bool) -> bool {
        if !self.fw_enabled {
            return false;
        }
        let Some(s) = self.sessions.get(id) else {
            return false;
        };
        let Some(feed) = s.caps.as_ref().and_then(|c| c.firmware_feed.clone()) else {
            return false;
        };
        let key = Self::fw_key(&s.info);
        if !self.fw.due(&key, force) {
            return false;
        }
        self.fw.touch(&key);
        self.fw.save();
        let last_fp = self
            .fw
            .devices
            .get(&key)
            .map(|e| e.fingerprint.clone())
            .unwrap_or_default();
        let cur_fw = s.info.firmware.clone();
        let out = self.out.clone();
        let did = id.clone();
        if force {
            self.fw_pending.insert(id.clone());
        }
        std::thread::spawn(move || {
            let res = devhub_update::check(&feed, cur_fw.as_deref(), &last_fp).map_err(|e| e.0);
            let _ = out.unbounded_send(Msg::FwResult { id: did, res });
        });
        true
    }

    /// 「今すぐ確認」— 開いている全セッションの feed を確認する。飛んだ件数。
    pub fn check_all_firmware(&mut self, force: bool) -> usize {
        let ids: Vec<DeviceId> = self.sessions.keys().cloned().collect();
        ids.iter()
            .filter(|id| self.check_firmware(id, force))
            .count()
    }

    /// 更新カード/バッジを閉じる (同じ指紋では再通知しない)。
    pub fn fw_dismiss(&mut self, id: &DeviceId) {
        let Some(st) = self.fw_status.get_mut(id) else {
            return;
        };
        st.new_available = false;
        let fp = st.fingerprint.clone();
        if let Some(s) = self.sessions.get(id) {
            let key = Self::fw_key(&s.info);
            self.fw.devices.entry(key).or_default().dismissed = fp;
            self.fw.save();
        }
    }

    /// ワーカーからの結果を取り込む。戻り値: トーストに出す (文, エラーか)。
    /// ドライバが掴んだ休眠/バッテリーの変化をセッションと一覧へ反映する
    /// (バックエンド発の `HubEvent::Info` と、ワーカー発の `Msg::Info` の共通処理)。
    fn on_info(&mut self, id: &DeviceId, info: &DeviceInfo) {
        let mut woke = false;
        // EID 検出などで機種 (name/model) が確定・変更された → caps も変わる
        // ので Job::Open で info+caps を取り直す。
        let mut renamed = false;
        if let Some(s) = self.sessions.get_mut(id) {
            // 休眠→覚醒の遷移: 寝ている間に読まれた空の状態を読み直す。
            woke = s.info.asleep && !info.asleep;
            renamed = s.info.model != info.model || s.info.name != info.name;
            s.info.asleep = info.asleep;
            if woke {
                // 揮発性設定 (ポインタ速度など) の復元を次の読み込みで行う
                // (on_woke / Opened(woke) と同じ扱い。これが無いと再接続直後の
                // 読みで既定値が保存され、希望値が失われる)。
                s.restored = false;
                s.wake_restore = true;
            }
            if info.battery.is_some() {
                s.info.battery = info.battery;
            }
            if renamed {
                s.info.name = info.name.clone();
                s.info.model = info.model.clone();
                let _ = s.tx.send(Job::Open);
            }
        }
        if let Some(d) = self.devices.iter_mut().find(|d| d.id == *id) {
            d.asleep = info.asleep;
            if renamed {
                d.name = info.name.clone();
                d.model = info.model.clone();
            }
            if info.battery.is_some() {
                d.battery = info.battery;
            }
        }
        if woke {
            self.reload_inner(id, false);
        }
    }

    /// 起床通知 (HubEvent::Woke): 揮発性設定の即時書き戻しはドライバ側で
    /// 済んでいる。ここでは asleep を解除し、全設定の読み直しと差分復元
    /// (冪等な後段保険) を非同期に行う。開き直しはしない。
    fn on_woke(&mut self, id: &DeviceId) {
        diag_log(&format!("woke notification: {id}"));
        {
            let Some(s) = self.sessions.get_mut(id) else {
                return;
            };
            s.info.asleep = false;
            s.restored = false;
            s.wake_restore = true;
            let _ = s.tx.send(Job::MarkAwake);
        }
        if let Some(d) = self.devices.iter_mut().find(|d| d.id == *id) {
            d.asleep = false;
        }
        self.reload_inner(id, false);
    }

    pub fn handle(&mut self, msg: Msg) -> Option<(String, bool)> {
        match msg {
            Msg::Scanned { gen, .. } if gen != self.scan_gen => {
                // バックエンド切替などで遅れて届いた古い列挙は捨てる。
                None
            }
            Msg::Scanned {
                res: Ok(mut list), ..
            } => {
                self.scanned = true;
                // 抜かれたデバイスのセッションを閉じる。
                self.sessions
                    .retain(|id, _| list.iter().any(|d| d.id == *id));
                for d in &mut list {
                    // 前回の一覧/セッションのバッテリー値を引き継ぐ (scan は battery を持たない)。
                    if d.battery.is_none() {
                        d.battery = self
                            .devices
                            .iter()
                            .find(|o| o.id == d.id)
                            .and_then(|o| o.battery)
                            .or_else(|| self.sessions.get(&d.id).and_then(|s| s.info.battery));
                    }
                    if let Some(s) = self.sessions.get_mut(&d.id) {
                        // asleep は scan が知らない — セッション (ドライバ) の値を一覧へ。
                        // 逆方向 (d→s) で上書きすると 2 秒ごとに asleep が消える。
                        d.asleep = s.info.asleep;
                        // ドングル内側機種の確定名も同様 (列挙は受信機名を返す)。
                        if s.info.model != d.model {
                            d.name = s.info.name.clone();
                            d.model = s.info.model.clone();
                        }
                        if d.battery.is_none() {
                            d.battery = s.info.battery;
                        }
                    }
                }
                self.devices = list;
                // バッテリー/通知を得るため、対応デバイスのセッションを裏で開いておく
                // (画面は開かない。open() は既開なら何もしない)。
                let ids: Vec<DeviceId> = self
                    .devices
                    .iter()
                    .filter(|d| d.supported)
                    .map(|d| d.id.clone())
                    .collect();
                for id in ids {
                    if !self.sessions.contains_key(&id) {
                        self.open(&id, false);
                    }
                }
                None
            }
            Msg::Scanned { res: Err(e), .. } => {
                self.scanned = true;
                Some((format!("デバイスの列挙に失敗: {e}"), true))
            }
            Msg::Opened { id, info, caps, woke } => {
                if let Some(s) = self.sessions.get_mut(&id) {
                    if woke {
                        // スリープ復帰で開き直した。揮発性設定 (ポインタ
                        // 速度など) はデバイス側で既定に戻っているので、
                        // 続く状態読み込みで前回状態の復元をもう一度行う。
                        s.restored = false;
                        s.wake_restore = true;
                    }
                    if let Some(d) = self.devices.iter_mut().find(|d| d.id == id) {
                        d.asleep = info.asleep;
                        // ドングル内側機種の確定で name/model が変わりうる
                        // (EID 検出 — mousefit8::maybe_detect)。
                        d.name = info.name.clone();
                        d.model = info.model.clone();
                        if info.battery.is_some() {
                            d.battery = info.battery;
                        }
                    }
                    s.info = info;
                    s.caps = Some(*caps);
                    send_read(s);
                    // 軸名を裏で取る (ベンダー API、失敗しても何も変わらない)。
                    if let (Some(bid), Some(pc)) = (
                        s.info.board_id,
                        s.caps
                            .as_ref()
                            .and_then(|c| c.keyboard.as_ref())
                            .and_then(|k| k.perf.as_ref()),
                    ) {
                        if !pc.switch_ids.is_empty() {
                            let (vid, pid) = (s.info.vid, s.info.pid);
                            let out = self.out.clone();
                            let did = id.clone();
                            std::thread::spawn(move || {
                                if let Ok(names) =
                                    devhub_update::sparklink_axis_names(bid, vid, pid)
                                {
                                    let _ = out.unbounded_send(Msg::AxisNames { id: did, names });
                                }
                            });
                        }
                    }
                }
                // 開き終わったら更新を確認 (24h 以内なら中で跳ぶ)。
                self.check_firmware(&id, false);
                None
            }
            Msg::PollRate { id, stats } => {
                if let Some(s) = self.sessions.get_mut(&id) {
                    s.poll = stats;
                }
                None
            }
            Msg::AxisNames { id, names } => {
                if let Some(s) = self.sessions.get_mut(&id) {
                    if let Some(pc) = s
                        .caps
                        .as_mut()
                        .and_then(|c| c.keyboard.as_mut())
                        .and_then(|k| k.perf.as_mut())
                    {
                        for (i, id2) in pc.switch_ids.iter().enumerate() {
                            if let Some(n) = names.get(id2) {
                                if let Some(slot) = pc.switch_types.get_mut(i) {
                                    *slot = format!("{n} (軸 {id2})");
                                }
                            }
                        }
                    }
                }
                None
            }
            Msg::OpenFailed { id, err } => {
                if let Some(s) = self.sessions.get_mut(&id) {
                    s.status = Status::Failed(err);
                }
                None
            }
            Msg::State { id, gen, state } => {
                let mut restore: Vec<Change> = Vec::new();
                let mut toast = None;
                if let Some(s) = self.sessions.get_mut(&id) {
                    // この読み込みの発行より後に投入した未確定の変更を重ねる — 古い
                    // 読み出しで楽観的な変更を巻き戻さない (それらはまだ実行中)。
                    // `gen` は応答側が持つ世代なので、後続の読み込み発行より
                    // 先に届いた遅延応答でも正しく重ねられる。
                    let mut st = *state;
                    for (seq, c) in &s.pending_changes {
                        if *seq > gen {
                            apply_local(&mut st, c);
                        }
                    }
                    s.state = Some(st.clone());
                    s.status = Status::Ready;
                    if self.restore_last {
                        // 前回の状態として保存する (読みが欠けても項目を落とさ
                        // ないマージ保存)。復元の判定は保存より先に、保存済み
                        // の値で行う。復帰直後の読みは揮発性設定が既定に戻って
                        // おり、先に保存すると保存側まで既定値で上書きされて
                        // 復元できない。
                        //
                        // 復元の範囲:
                        // - 起床・再接続直後 (wake_restore): 揮発性設定全体
                        //   (ポインタ速度・Fn 切替・ボタン割り当て)。以前は
                        //   ポインタ速度だけに絞っていたため、接続先切替や
                        //   スリープ復帰で割り当てが戻らなかった。
                        // - 起動直後 (!restored): 全項目。
                        // - それ以外の読み (手動再読み込み等): ポインタ速度と
                        //   割り当てだけの修復 (定期修復の後段保険)。
                        // すべての経路に repair_last のスロットルを掛ける。
                        // スロットル中は wake_restore/restored を消費せず、
                        // 次の読みで再試行する。caps が揮発性項目を欠く読み
                        // (睡眠中に開いた等) では復元を消費せず、部分的な書き込み
                        // もスロットルが許すときだけ行う。
                        let saved = crate::laststate::load(&s.info.model);
                        if !s.info.asleep {
                            if let (Some(caps), Some(saved)) = (&s.caps, &saved) {
                                if state_compatible(caps, saved).is_ok() {
                                    let all = repair_diff(caps, &st, saved);
                                    let incomplete =
                                        volatile_restore_incomplete(caps, saved);
                                    let now = Instant::now();
                                    let wake_path = s.wake_restore;
                                    let initial_path = !wake_path && !s.restored;
                                    let (wake_pending, wanted): (bool, Vec<Change>) = if wake_path {
                                        let (pending, filtered) =
                                            wake_restore_filter(true, false, all);
                                        if incomplete {
                                            diag_log(&format!(
                                                "wake restore incomplete (caps missing volatile): {}",
                                                s.info.model
                                            ));
                                        }
                                        (pending, filtered)
                                    } else if initial_path {
                                        (false, all)
                                    } else {
                                        (
                                            false,
                                            all.into_iter()
                                                .filter(|c| {
                                                    matches!(c, Change::Setting { id, .. }
                                                        if is_periodic_repair_setting(id))
                                                })
                                                .collect(),
                                        )
                                    };
                                    if wanted.is_empty() && !incomplete {
                                        // 復元すべき差分が無い健全な読み。
                                        s.repair_fail_streak = 0;
                                    }
                                    let throttled = !wanted.is_empty()
                                        && !should_attempt_repair(
                                            s.repair_last.as_ref(),
                                            now,
                                            &wanted,
                                            s.repair_fail_streak,
                                        );
                                    if !throttled {
                                        if !incomplete {
                                            if wake_path {
                                                s.wake_restore = wake_pending;
                                                s.restored = true;
                                            } else if initial_path {
                                                s.restored = true;
                                            }
                                        }
                                        restore = wanted;
                                    }
                                    if !restore.is_empty() {
                                        diag_log(&format!(
                                            "restore {} change(s) for {}: {:?}",
                                            restore.len(),
                                            s.info.model,
                                            restore
                                                .iter()
                                                .filter_map(|c| match c {
                                                    Change::Setting { id, .. } =>
                                                        Some(id.as_str()),
                                                    _ => None,
                                                })
                                                .collect::<Vec<_>>()
                                        ));
                                        s.repair_last = Some((now, restore.clone()));
                                    }
                                }
                            }
                        }
                        crate::laststate::save(
                            &s.info.model,
                            &preserve_volatile_desired(saved.as_ref(), &st),
                        );
                    }
                    if s.read_notify {
                        s.read_notify = false;
                        toast = Some((format!("{} の設定を読み込みました", s.info.name), false));
                    }
                }
                for c in restore {
                    self.apply(&id, c);
                }
                toast
            }
            Msg::VolatileState { id, state } => {
                // 定期修復: 読めた揮発性設定が前回状態と違えば書き戻す。
                // 読めなかった項目 (空) はスリープ中とみなし何もしない。
                let mut restore: Vec<Change> = Vec::new();
                if self.restore_last && !state.settings.is_empty() {
                    if let Some(s) = self.sessions.get_mut(&id) {
                        if !s.info.asleep {
                            // 表示側の状態も実機の読みに合わせる。
                            if let Some(cur) = s.state.as_mut() {
                                for (k, v) in &state.settings {
                                    cur.settings.insert(k.clone(), v.clone());
                                }
                            }
                            let mut diff_computed = false;
                            if let (Some(caps), Some(saved), Some(cur)) = (
                                &s.caps,
                                &crate::laststate::load(&s.info.model),
                                &s.state,
                            ) {
                                restore = repair_diff(caps, cur, saved)
                                    .into_iter()
                                    .filter(|c| {
                                        matches!(c, Change::Setting { id, .. }
                                            if is_periodic_repair_setting(id)
                                                && state.settings.contains_key(id))
                                    })
                                    .collect();
                                diff_computed = true;
                            }
                            if diff_computed && restore.is_empty() {
                                // 定期修復の差分が無い健全な読み。
                                s.repair_fail_streak = 0;
                            }
                            if !restore.is_empty()
                                && !should_attempt_repair(
                                    s.repair_last.as_ref(),
                                    Instant::now(),
                                    &restore,
                                    s.repair_fail_streak,
                                )
                            {
                                restore.clear();
                            }
                            if !restore.is_empty() {
                                diag_log(&format!(
                                    "periodic repair {} change(s) for {}: {:?}",
                                    restore.len(),
                                    s.info.model,
                                    restore
                                        .iter()
                                        .filter_map(|c| match c {
                                            Change::Setting { id, .. } => Some(id.as_str()),
                                            _ => None,
                                        })
                                        .collect::<Vec<_>>()
                                ));
                                s.repair_last =
                                    Some((std::time::Instant::now(), restore.clone()));
                            }
                        }
                    }
                }
                for c in restore {
                    self.apply(&id, c);
                }
                None
            }
            Msg::ReadFailed { id, err } => {
                if let Some(s) = self.sessions.get_mut(&id) {
                    s.read_notify = false;
                    if s.state.is_none() {
                        s.status = Status::Failed(err.clone());
                    }
                }
                Some((format!("読み込みに失敗: {err}"), true))
            }
            Msg::DirectDrive { id, err } => {
                let s = self.sessions.get_mut(&id)?;
                if let Some(e) = err {
                    // 失敗したら実機プレビューを止めて実機点灯をファームへ戻し、状態を読み直す。
                    s.dd_on = false;
                    let _ = s.tx.send(Job::DdStop);
                    send_read(s);
                    return Some((format!("実機プレビューに失敗: {e}"), true));
                }
                None
            }
            Msg::DdStopFailed { id, err } => {
                self.sessions.get(&id)?;
                Some((format!("DirectDrive 停止後の点灯復元に失敗: {err}"), true))
            }
            Msg::LiveLight { id, colors } => {
                if let Some(s) = self.sessions.get_mut(&id) {
                    if s.live_lit {
                        s.live_rgb = colors;
                    }
                }
                None
            }
            Msg::TravelStopped { id } => {
                let s = self.sessions.get_mut(&id)?;
                if !s.travel_on {
                    return None; // ユーザーが既に止めた後の失敗
                }
                s.travel_on = false;
                s.travel.clear();
                s.axis.clear();
                Some(("ライブ測定がデバイス側で停止しました".into(), true))
            }
            Msg::Applied { id, err } => {
                let s = self.sessions.get_mut(&id)?;
                s.pending = s.pending.saturating_sub(1);
                let done = s.pending_changes.pop_front();
                if let Some(e) = err {
                    let now = Instant::now();
                    diag_log(&format!(
                        "apply failed: {} change={} err={e}",
                        s.info.model,
                        change_label(done.as_ref().map(|(_, c)| c)),
                    ));
                    s.repair_fail_streak = s.repair_fail_streak.saturating_add(1);
                    // 実機の値へ戻す (同一セッションでは 15 秒に 1 回まで)。
                    if should_read_after_error(s.last_error_read, now) {
                        s.last_error_read = Some(now);
                        send_read(s);
                    }
                    let toast = format!("書き込みに失敗: {e}");
                    if should_show_error_toast(s.last_error_toast.as_ref(), now, &toast) {
                        s.last_error_toast = Some((toast.clone(), now));
                        return Some((toast, true));
                    }
                    return None;
                }
                // 成功した状態は前回の状態として保存しておく (起動時復元の元)。
                // ただし揮発性設定の希望値は、今回適用した項目以外は保存済み
                // の値を守る。再接続直後の既定値が表示状態に残ったまま別項目
                // を適用すると、希望値まで既定値で上書きされてしまうため。
                if self.restore_last {
                    if let Some(st) = &s.state {
                        let saved = crate::laststate::load(&s.info.model);
                        let except = match &done {
                            Some((_, Change::Setting { id, .. })) => Some(id.as_str()),
                            _ => None,
                        };
                        crate::laststate::save(
                            &s.info.model,
                            &preserve_volatile_desired_except(saved.as_ref(), st, except),
                        );
                    }
                }
                // 割り当て (reprog_*) の成功もトーストで知らせる (失敗時は上の
                // トーストが出るが、成功はヘッダの同期ドットだけだった)。
                // 直後に同じ設定の変更が控えている場合は、間引かれた中間値の
                // 確定通知なので出さない (最終値の Applied で 1 回だけ出る)。
                if let Some((_, Change::Setting { id: sid, value })) = &done {
                    let superseded = s.pending_changes.iter().any(|(_, c)| {
                        matches!(c, Change::Setting { id: next, .. } if next == sid)
                    });
                    if sid.starts_with("reprog_") && !superseded {
                        return Some((
                            assignment_applied_message(s.caps.as_ref(), sid, value.as_choice()),
                            false,
                        ));
                    }
                }
                None
            }
            Msg::ProfileSwitched { id, err } => {
                let s = self.sessions.get_mut(&id)?;
                s.switching_profile = false;
                s.pending = s.pending.saturating_sub(1);
                if let Some(e) = err {
                    // 切替か直後の読み直しに失敗 — どの構成の値か分からないので
                    // 状態を捨てて読み直す (古い値を別構成へ書き戻さない)。
                    s.state = None;
                    s.switch_failed = true;
                    send_read(s);
                    return Some((format!("構成の切替に失敗: {e}"), true));
                }
                None
            }
            Msg::ActionDone { id, label, result } => {
                let s = self.sessions.get_mut(&id)?;
                s.running = None;
                match result {
                    Ok(o) => {
                        if o.reload {
                            send_read(s);
                        }
                        Some((
                            o.message
                                .unwrap_or_else(|| format!("{label}: 完了しました")),
                            false,
                        ))
                    }
                    Err(e) => Some((format!("{label}: {e}"), true)),
                }
            }
            Msg::Info { id, info } => {
                self.on_info(&id, &info);
                None
            }
            Msg::Battery { id, battery } => {
                let mut warn = None;
                if let Some(s) = self.sessions.get_mut(&id) {
                    s.info.battery = Some(battery);
                    if let Some(p) = battery.percent {
                        if p <= 15 && !battery.charging && !s.low_battery_warned {
                            s.low_battery_warned = true;
                            warn = Some((
                                format!("{} のバッテリー残量が {p}% です", s.info.name),
                                true,
                            ));
                        }
                        if p > 30 {
                            s.low_battery_warned = false;
                        }
                    }
                }
                if warn.is_some() {
                    if let Some(d) = self.devices.iter_mut().find(|d| d.id == id) {
                        d.battery = Some(battery);
                    }
                    return warn;
                }
                if let Some(d) = self.devices.iter_mut().find(|d| d.id == id) {
                    d.battery = Some(battery);
                }
                None
            }
            Msg::LockKeys { id, locks } => {
                self.lock_keys.insert(id, locks);
                None
            }
            Msg::Travel { id, depths, axis } => {
                if let Some(s) = self.sessions.get_mut(&id) {
                    if s.travel_on {
                        s.travel_max = depths.iter().fold(s.travel_max, |a, &b| a.max(b));
                        s.travel = depths;
                        s.axis = axis;
                    }
                }
                None
            }
            Msg::Buttons { id, buttons } => {
                if let Some(s) = self.sessions.get_mut(&id) {
                    if s.travel_on {
                        s.buttons = buttons;
                    }
                }
                None
            }
            Msg::FwResult { id, res } => {
                let manual = self.fw_pending.remove(&id);
                let mut st = match res {
                    Ok(st) => st,
                    Err(e) => {
                        // 手動確認の失敗は報告、自動確認の失敗は静かに捨てる。
                        return manual.then(|| (format!("ファームウェアの確認に失敗: {e}"), true));
                    }
                };
                let s = self.sessions.get(&id)?;
                let key = Self::fw_key(&s.info);
                let name = s.info.name.clone();
                // 同じ指紋を以前 dismiss していれば今回も出さない。
                let dismissed =
                    self.fw.devices.get(&key).is_some_and(|e| {
                        e.dismissed == st.fingerprint && !st.fingerprint.is_empty()
                    });
                let entry = self.fw.devices.entry(key).or_default();
                if !st.fingerprint.is_empty() {
                    entry.fingerprint = st.fingerprint.clone();
                }
                self.fw.save();
                st.new_available = st.new_available && !dismissed;
                let fresh = st.new_available;
                self.fw_status.insert(id, st);
                if !fresh {
                    return manual.then(|| (format!("{name} のファームウェアは最新です"), false));
                }
                if self.fw_native {
                    let _ = notify_rust::Notification::new()
                        .summary("Device HUB")
                        .body(&format!("{name} の新しいファームウェアが公開されています"))
                        .show();
                }
                Some((
                    format!("{name} の新しいファームウェアが公開されています"),
                    false,
                ))
            }
            Msg::Event(ev) => {
                match ev {
                    HubEvent::DevicesChanged => self.scan(),
                    HubEvent::StateChanged(id) => self.reload_inner(&id, false),
                    HubEvent::Battery(id, b) => {
                        if let Some(s) = self.sessions.get_mut(&id) {
                            s.info.battery = Some(b);
                        }
                        if let Some(d) = self.devices.iter_mut().find(|d| d.id == id) {
                            d.battery = Some(b);
                        }
                    }
                    HubEvent::LockKeys(id, locks) => {
                        self.lock_keys.insert(id, locks);
                    }
                    HubEvent::HostSwitchRequested { id, from, to } => {
                        let targets = host_follow_targets(self.host_follow, &id, &self.devices);
                        let mut followed = 0usize;
                        for target in &targets {
                            // host_switch を持たないキーボード (他社製品等) や未オープンの
                            // セッションはスキップし、不要なエラー通知を出さない。
                            let has_host_switch = self
                                .sessions
                                .get(&target)
                                .and_then(|s| s.caps.as_ref())
                                .is_some_and(|c| c.setting("host_switch").is_some());
                            if !has_host_switch {
                                continue;
                            }
                            self.apply(
                                target,
                                Change::Setting {
                                    id: "host_switch".into(),
                                    value: SettingValue::Choice(to as i64),
                                },
                            );
                            followed += 1;
                        }
                        // 通知が「切替要求」(まだ切り替わっていない) の機種では
                        // 切替元自身も送らないと動かない。既に離脱済みなら
                        // 送信は失敗するだけなので、キーボードの後に送る。
                        // ただし失敗トーストで驚かせないよう、切替元の
                        // セッションがまだ応答可能 (asleep でない) ときだけ。
                        if self.host_follow
                            && followed > 0
                            && self
                                .devices
                                .iter()
                                .any(|d| d.id == id && !d.asleep && d.kind == DeviceKind::Mouse)
                        {
                            self.apply(
                                &id,
                                Change::Setting {
                                    id: "host_switch".into(),
                                    value: SettingValue::Choice(to as i64),
                                },
                            );
                        }
                        if followed > 0 {
                            return Some((
                                format!(
                                    "接続先切替を検知 ({} → {}): キーボードも接続先{}へ切り替えます",
                                    from + 1,
                                    to + 1,
                                    to + 1
                                ),
                                false,
                            ));
                        }
                    }
                    HubEvent::Info(id, info) => self.on_info(&id, &info),
                    HubEvent::Woke(id) => self.on_woke(&id),
                    HubEvent::Progress {
                        id,
                        label,
                        fraction,
                        done,
                    } => {
                        if let Some(s) = self.sessions.get_mut(&id) {
                            s.progress = if done { None } else { Some((label, fraction)) };
                        }
                    }
                }
                None
            }
        }
    }
}

// ------------------------------------------------------------------ ワーカー

/// Easy-Switch 連動で追従させるキーボード一覧を返す純粋関数。
/// 連動 ON かつ切替元が Mouse のときだけ、他デバイスの Keyboard を対象にする。
fn host_follow_targets(
    host_follow: bool,
    source_id: &DeviceId,
    devices: &[DeviceInfo],
) -> Vec<DeviceId> {
    if !host_follow {
        return Vec::new();
    }
    let Some(src) = devices.iter().find(|d| d.id == *source_id) else {
        return Vec::new();
    };
    if src.kind != DeviceKind::Mouse {
        return Vec::new();
    }
    devices
        .iter()
        .filter(|d| d.id != *source_id && d.kind == DeviceKind::Keyboard)
        .map(|d| d.id.clone())
        .collect()
}

/// 読み込み/再オープンを要求する — 世代を記録するので、それ以降に投入した
/// 未確定の変更は `Msg::State` 着信時に確定状態へ重ねる (巻き戻さない)。
fn send_read(s: &mut Session) {
    s.read_seq = s.submit_seq;
    let _ = s.tx.send(Job::Read {
        gen: s.read_seq,
    });
}

/// 割り当て適用トーストの文面。caps の表示名から「検索キー → 再生/一時停止」の
/// 形を作る。表示名や選択肢が引けない場合は、引けた範囲・汎用文面に倒す。
fn assignment_applied_message(caps: Option<&Capabilities>, sid: &str, choice: i64) -> String {
    let spec = caps
        .into_iter()
        .flat_map(|c| c.settings.iter())
        .find(|sp| sp.id == sid);
    match spec {
        Some(spec) => {
            if let SettingKind::Choice { options } = &spec.kind {
                if let Some(opt) = options.iter().find(|o| o.value == choice) {
                    return format!("割り当てを適用しました: {} → {}", spec.label, opt.label);
                }
            }
            format!("割り当てを適用しました: {}", spec.label)
        }
        None => "割り当てを適用しました".to_string(),
    }
}

fn send_open(s: &mut Session) {
    s.read_seq = s.submit_seq;
    let _ = s.tx.send(Job::Open);
}

/// 連続するジョブだけを間引く。途中の読み込み・操作や別の変更は先行する書き込みを
/// 前提にすることがある。省いた Apply も UI の書き込み待ち件数には含まれる。
fn coalesce_jobs(jobs: impl IntoIterator<Item = Job>) -> (Vec<Job>, usize) {
    let mut kept = Vec::new();
    let mut skipped_applies = 0;
    for job in jobs {
        let replace = match (kept.last(), &job) {
            (Some(Job::Apply(prev)), Job::Apply(next)) if prev.is_superseded_by(next) => {
                skipped_applies += 1;
                true
            }
            (Some(Job::DirectDrive { .. }), Job::DirectDrive { .. }) => true,
            _ => false,
        };
        if replace {
            kept.pop();
        }
        kept.push(job);
    }
    (kept, skipped_applies)
}

fn worker(
    backend: Arc<dyn HubBackend>,
    id: DeviceId,
    rx: mpsc::Receiver<Job>,
    out: UnboundedSender<Msg>,
) {
    let mut driver: Option<Arc<dyn DeviceDriver>> = None;
    let mut vidpid: Option<(u16, u16)> = None;
    let mut travel = false;
    // ライブ点灯色ポーリング (ライティング画面表示中のみ)。~33ms 間隔 —
    // 実測で 9 チャンクの往復は ~3.4ms (litpoll)。エフェクトの動きが滑らかに見える程度。
    let mut live_lit = false;
    let mut live_at = std::time::Instant::now();
    // divert の割り当て表 (割り当て元 CID → 割り当て先 CID)。カスタム
    // 割り当てがある間は短い周期で起きてイベントを拾い、実行する。
    let mut divert_map: HashMap<u16, u16> = HashMap::new();
    // HID++ 機器のスリープ状態 (バッテリー確認で追う)。寝入り/復帰の
    // 遷移検知用で、他ドライバでは使わない。
    let mut asleep: Option<bool> = None;
    // 応答なしが何回続いたか。1 回の取りこぼしでは寝入りと断定しない
    // (誤った復帰扱いで開き直し＋復元が回り続けるのを防ぐ)。
    let mut fail_streak: u32 = 0;
    // ロックキー状態の前回通知値 (変化時だけ送る)。
    let mut last_locks: Option<LockKeys> = None;
    let send = |m: Msg| out.unbounded_send(m).is_ok();
    loop {
        let first = if travel || live_lit {
            // travel 中は深さ優先の 33ms、点灯色ポーリングも同じ 33ms 周期。
            let wait = 33;
            match rx.recv_timeout(Duration::from_millis(wait)) {
                Ok(j) => Some(j),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else if !divert_map.is_empty() {
            // divert の割り当てがある間は 40ms で起きてイベントを拾う。
            match rx.recv_timeout(Duration::from_millis(40)) {
                Ok(j) => Some(j),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match rx.recv() {
                Ok(j) => Some(j),
                Err(_) => return,
            }
        };
        let (kept, skipped) = coalesce_jobs(first.into_iter().chain(rx.try_iter()));
        for _ in 0..skipped {
            if !send(Msg::Applied {
                id: id.clone(),
                err: None,
            }) {
                return;
            }
        }
        for job in kept {
            // 書き込み系ジョブの前にドライバを失っていたら、開き直してから処理する。
            // 一時的な Disconnected (無線機器のスリープ等) でドライバを捨てた後に
            // 「デバイスが開かれていません」で全ての書き込みが失敗し続けるのを防ぐ。
            if driver.is_none()
                && matches!(
                    job,
                    Job::Apply(_) | Job::Profile { .. } | Job::Action { .. }
                )
            {
                if let Ok(d) = backend.driver(&id) {
                    vidpid = Some((d.info().vid, d.info().pid));
                    driver = Some(d);
                }
            }
            let ok = match job {
                Job::Open => match backend.driver(&id) {
                    Ok(d) => {
                        let info = d.info();
                        if info.driver == DriverKind::Hidpp {
                            asleep = Some(info.asleep);
                        }
                        let caps = d.caps();
                        vidpid = Some((info.vid, info.pid));
                        driver = Some(d);
                        let mut sent = send(Msg::Opened {
                            id: id.clone(),
                            info,
                            caps: Box::new(caps),
                            woke: false,
                        });
                        if sent {
                            if let Some(d) = &driver {
                                if let Ok(lk) = d.lock_keys() {
                                    if last_locks != Some(lk) {
                                        last_locks = Some(lk);
                                        sent = send(Msg::LockKeys {
                                            id: id.clone(),
                                            locks: lk,
                                        });
                                    }
                                }
                            }
                        }
                        sent
                    }
                    Err(e) => send(Msg::OpenFailed {
                        id: id.clone(),
                        err: e.to_string(),
                    }),
                },
                Job::Read { gen } => {
                    // ドライバを失っていたら開き直してから読む (書き込み失敗で
                    // 捨てた後に読み・検知が止まり続けるのを防ぐ)。
                    if driver.is_none() {
                        if let Ok(d) = backend.driver(&id) {
                            vidpid = Some((d.info().vid, d.info().pid));
                            driver = Some(d);
                            diag_log(&format!("driver reopened on read: {id}"));
                        }
                    }
                    match driver.as_ref().map(|d| d.read()) {
                    Some(Ok(st)) => {
                        divert_map = crate::divert::map_from_state(&st);
                        let mut sent = send(Msg::State {
                            id: id.clone(),
                            gen,
                            state: Box::new(st),
                        });
                        if sent {
                            if let Some(d) = &driver {
                                if let Ok(lk) = d.lock_keys() {
                                    if last_locks != Some(lk) {
                                        last_locks = Some(lk);
                                        sent = send(Msg::LockKeys {
                                            id: id.clone(),
                                            locks: lk,
                                        });
                                    }
                                }
                            }
                        }
                        sent
                    }
                    Some(Err(e)) => {
                        if matches!(e, devhub_core::backend::HubError::Disconnected) {
                            backend.invalidate(&id);
                            driver = None; // 古いハンドルを捨て、再オープンで取り直す。
                        }
                        send(Msg::ReadFailed {
                            id: id.clone(),
                            err: e.to_string(),
                        })
                    }
                    None => true,
                    }
                }
                Job::VolatileRead { ids } => {
                    if driver.is_none() {
                        // 失ったドライバは定期修復のたびに開き直しを試みる。
                        // 開けたら起床扱いで全読み直し＋復元へ回す。
                        match backend.driver(&id) {
                            Ok(d) => {
                                let info = d.info();
                                let caps = d.caps();
                                vidpid = Some((info.vid, info.pid));
                                asleep = Some(info.asleep);
                                driver = Some(d);
                                diag_log(&format!("driver reopened on repair tick: {id}"));
                                send(Msg::Opened {
                                    id: id.clone(),
                                    info,
                                    caps: Box::new(caps),
                                    woke: true,
                                })
                            }
                            Err(_) => true,
                        }
                    } else {
                        match driver.as_ref().map(|d| d.read_settings(&ids)) {
                            Some(Ok(st)) => send(Msg::VolatileState {
                                id: id.clone(),
                                state: Box::new(st),
                            }),
                            Some(Err(e)) => {
                                if matches!(
                                    e,
                                    devhub_core::backend::HubError::Disconnected
                                ) {
                                    backend.invalidate(&id);
                                    driver = None;
                                    diag_log(&format!(
                                        "driver lost on repair read: {id}"
                                    ));
                                }
                                true
                            }
                            None => true,
                        }
                    }
                }
                Job::Apply(c) => {
                    let (err, dead) = match &driver {
                        Some(d) => match d.apply(&c) {
                            Ok(()) => (None, false),
                            Err(e) => (
                                Some(e.to_string()),
                                matches!(e, devhub_core::backend::HubError::Disconnected),
                            ),
                        },
                        None => (Some("デバイスが開かれていません".into()), false),
                    };
                    if dead {
                        backend.invalidate(&id);
                        driver = None;
                    }
                    // 割り当ての適用が成功したら divert 表も即座に合わせる
                    // (次の読み直しを待たずにキーへ反映する)。
                    if err.is_none() {
                        if let Change::Setting { id: sid, value } = &c {
                            if let Some(hex) = sid.strip_prefix("reprog_") {
                                if let Ok(cid) = u16::from_str_radix(hex, 16) {
                                    let choice = value.as_choice();
                                    if choice == 0 {
                                        divert_map.remove(&cid);
                                    } else if choice == -1 {
                                        // 「無効」: 割り当て先 0 (何もしない)。
                                        divert_map.insert(cid, 0);
                                    } else {
                                        divert_map.insert(cid, choice as u16);
                                    }
                                }
                            }
                        }
                    }
                    send(Msg::Applied {
                        id: id.clone(),
                        err,
                    })
                }
                // 構成切替: 書き込みに成功したら全設定を読み直してから報告する。
                Job::Profile { profile: p, gen } => {
                    let (err, dead) = match &driver {
                        Some(d) => match d.apply(&Change::Profile(p)) {
                            Ok(()) => match d.read() {
                                Ok(st) => {
                                    divert_map = crate::divert::map_from_state(&st);
                                    send(Msg::State {
                                        id: id.clone(),
                                        gen,
                                        state: Box::new(st),
                                    });
                                    (None, false)
                                }
                                Err(e) => (
                                    Some(e.to_string()),
                                    matches!(e, devhub_core::backend::HubError::Disconnected),
                                ),
                            },
                            Err(e) => (
                                Some(e.to_string()),
                                matches!(e, devhub_core::backend::HubError::Disconnected),
                            ),
                        },
                        None => (Some("デバイスが開かれていません".into()), false),
                    };
                    if dead {
                        backend.invalidate(&id);
                        driver = None;
                    }
                    send(Msg::ProfileSwitched {
                        id: id.clone(),
                        err,
                    })
                }
                Job::Action {
                    id: aid,
                    label,
                    file,
                } => {
                    let (result, dead) = match &driver {
                        Some(d) => match d.run_action(&aid, file.as_deref()) {
                            Ok(o) => (Ok(o), false),
                            Err(e) => (
                                Err(e.to_string()),
                                matches!(e, devhub_core::backend::HubError::Disconnected),
                            ),
                        },
                        None => (Err("デバイスが開かれていません".into()), false),
                    };
                    if dead {
                        backend.invalidate(&id);
                        driver = None;
                    }
                    send(Msg::ActionDone {
                        id: id.clone(),
                        label,
                        result,
                    })
                }
                Job::Battery => {
                    if driver.is_none() {
                        // 書き込み失敗等でドライバを失った後も起床検知を止めない。
                        // 開き直せたら起床扱いで caps 取り直し＋復元へ回す。
                        if let Ok(d) = backend.driver(&id) {
                            let info = d.info();
                            if info.driver == DriverKind::Hidpp {
                                let caps = d.caps();
                                vidpid = Some((info.vid, info.pid));
                                asleep = Some(info.asleep);
                                driver = Some(d);
                                diag_log(&format!("driver reopened on wake poll: {id}"));
                                if !send(Msg::Opened {
                                    id: id.clone(),
                                    info,
                                    caps: Box::new(caps),
                                    woke: true,
                                }) {
                                    return;
                                }
                            } else {
                                driver = Some(d);
                            }
                        }
                    }
                    // HID++ (無線) は info() がバッテリー読みを兼ね、応答可否で
                    // asleep が分かる。寝入りはストアへ知らせ、復帰したら caps
                    // を取り直すために開き直す (寝ている間に開いたセッションは
                    // controls が空のまま固定され、状態の読み直しだけでは
                    // 割り当てが戻らないため)。他ドライバは従来どおり。
                    let polled = driver.as_ref().map(|d| d.info());
                    match polled {
                        Some(info) if info.driver == DriverKind::Hidpp => {
                            if info.asleep {
                                // 応答なし 1 回だけでは寝入りと断定しない。
                                // レシーバーの混雑で取りこぼしても、起きて
                                // いる機器を「復帰した」と誤認して開き直し＋
                                // 復元を繰り返さないため、2 回連続で初めて
                                // 寝入りにする。
                                fail_streak += 1;
                                if fail_streak >= 2 && asleep != Some(true) {
                                    asleep = Some(true);
                                    send(Msg::Info {
                                        id: id.clone(),
                                        info: Box::new(info),
                                    })
                                } else {
                                    true
                                }
                            } else {
                                fail_streak = 0;
                                let was = asleep;
                                asleep = Some(false);
                                let mut ok = true;
                                if was == Some(true) {
                                    if let Ok(d2) = backend.driver(&id) {
                                        let info2 = d2.info();
                                        let caps2 = d2.caps();
                                        vidpid = Some((info2.vid, info2.pid));
                                        driver = Some(d2);
                                        asleep = Some(info2.asleep);
                                        ok = send(Msg::Opened {
                                            id: id.clone(),
                                            info: info2,
                                            caps: Box::new(caps2),
                                            woke: true,
                                        });
                                    }
                                }
                                if ok {
                                    if let Some(b) = info.battery {
                                        ok = send(Msg::Battery {
                                            id: id.clone(),
                                            battery: b,
                                        });
                                    }
                                }
                                if ok {
                                    if let Some(d) = &driver {
                                        if let Ok(lk) = d.lock_keys() {
                                            if last_locks != Some(lk) {
                                                last_locks = Some(lk);
                                                ok = send(Msg::LockKeys {
                                                    id: id.clone(),
                                                    locks: lk,
                                                });
                                            }
                                        }
                                    }
                                }
                                ok
                            }
                        }
                        _ => {
                            let mut ok = match driver.as_ref().map(|d| d.battery()) {
                                Some(Ok(b)) => send(Msg::Battery {
                                    id: id.clone(),
                                    battery: b,
                                }),
                                _ => true,
                            };
                            if ok {
                                if let Some(d) = &driver {
                                    if let Ok(lk) = d.lock_keys() {
                                        if last_locks != Some(lk) {
                                            last_locks = Some(lk);
                                            ok = send(Msg::LockKeys {
                                                id: id.clone(),
                                                locks: lk,
                                            });
                                        }
                                    }
                                }
                            }
                            ok
                        }
                    }
                }
                Job::PollRate => {
                    // Raw Input の到達レート (プロセス内計測 — ドライバ不要)。
                    send(Msg::PollRate {
                        id: id.clone(),
                        stats: vidpid.and_then(|(v, p)| rawinput::stats(v, p)),
                    })
                }
                Job::Travel(on) => {
                    travel = on;
                    true
                }
                Job::DirectDrive { cells } => {
                    let err = match &driver {
                        Some(d) => d.direct_drive(0, &cells).err().map(|e| e.to_string()),
                        None => Some("デバイスが開かれていません".into()),
                    };
                    send(Msg::DirectDrive {
                        id: id.clone(),
                        err,
                    })
                }
                Job::DdStop => {
                    let result = driver.as_ref().map(|d| d.direct_drive_stop(0));
                    match result {
                        Some(Err(e)) if !matches!(e, HubError::Unsupported(_)) => {
                            // 終了時は UI が先に閉じている可能性がある。
                            send(Msg::DdStopFailed {
                                id: id.clone(),
                                err: e.to_string(),
                            })
                        }
                        _ => true,
                    }
                }
                Job::MarkAwake => {
                    asleep = Some(false);
                    fail_streak = 0;
                    true
                }
                Job::LiveLight(on) => {
                    live_lit = on;
                    // 即座に 1 回読めるよう過去時刻にしておく。
                    live_at = std::time::Instant::now()
                        .checked_sub(Duration::from_millis(33))
                        .unwrap_or_else(std::time::Instant::now);
                    true
                }
            };
            if !ok {
                return;
            }
        }
        // divert イベントの実行: キーボードのカスタム割り当ては、押下を
        // ホスト側で受けて割り当て先の動作を実行する (Options+ と同じ方式)。
        if !divert_map.is_empty() {
            if let Some(d) = &driver {
                for ev in d.take_divert_events() {
                    if let Some(&tid) = divert_map.get(&ev.cid) {
                        crate::divert::execute_task(tid, ev.pressed);
                    }
                }
            }
        }
        // 点灯色ポーリング — 非対応ドライバは即 Unsupported を返すので
        // 失敗しても次の tick でまた試すだけ (HID は叩かれない)。
        if live_lit && live_at.elapsed() >= Duration::from_millis(33) {
            live_at = std::time::Instant::now();
            if let Some(d) = &driver {
                if let Ok(colors) = d.live_lighting(0) {
                    if !send(Msg::LiveLight {
                        id: id.clone(),
                        colors,
                    }) {
                        return;
                    }
                }
            }
        }
        if travel {
            if let Some(d) = &driver {
                // マウス磁気ボタン → live_buttons。キーボードは live_axis
                // (生データ) 優先、非対応なら live_travel。
                if let Ok(buttons) = d.live_buttons() {
                    if !send(Msg::Buttons {
                        id: id.clone(),
                        buttons,
                    }) {
                        return;
                    }
                    continue;
                }
                let got = match d.live_axis() {
                    Ok(a) => Ok((a.iter().map(|s| s.route).collect::<Vec<_>>(), a)),
                    Err(_) => d.live_travel().map(|v| (v, Vec::new())),
                };
                match got {
                    Ok((depths, axis)) => {
                        if !send(Msg::Travel {
                            id: id.clone(),
                            depths,
                            axis,
                        }) {
                            return;
                        }
                    }
                    Err(_) => {
                        travel = false;
                        send(Msg::TravelStopped { id: id.clone() });
                    }
                }
            }
        }
    }
}

// ------------------------------------------------------------------ 楽観的な反映

/// `Change` を UI 側の状態へ反映する (ドライバの書き込みと同じ意味)。
pub fn apply_local(s: &mut DeviceState, change: &Change) {
    match change.clone() {
        Change::Setting { id, value } => {
            s.settings.insert(id, value);
        }
        Change::Profile(p) => s.profile.active = p,
        Change::ProfileName { index, name } => {
            if let Some(n) = s.profile.names.get_mut(index as usize) {
                *n = name;
            }
        }
        Change::DpiStages { stages, active } => {
            if let Some(m) = s.mouse.as_mut() {
                m.stages = stages;
                m.active_stage = active.min(m.stages.len().saturating_sub(1));
            }
        }
        Change::ActiveStage(a) => {
            if let Some(m) = s.mouse.as_mut() {
                m.active_stage = a;
            }
        }
        Change::Button { slot, action } => {
            if let Some(b) = s.mouse.as_mut().and_then(|m| m.buttons.get_mut(slot)) {
                *b = action;
            }
        }
        Change::Macro { slot, def } => {
            let list = if let Some(m) = s.mouse.as_mut() {
                &mut m.macros
            } else if let Some(k) = s.keyboard.as_mut() {
                &mut k.macros
            } else {
                return;
            };
            if slot < list.len() {
                list[slot] = def;
            }
        }
        Change::Lighting { area, state } => {
            s.lighting.insert(area, state);
        }
        Change::KeyMap { layer, key, action } => {
            if let Some(slot) = s
                .keyboard
                .as_mut()
                .and_then(|k| k.keymap.get_mut(layer as usize))
                .and_then(|l| l.get_mut(key))
            {
                *slot = action;
            }
        }
        Change::KeyMapReset { .. } => {
            // 既定値は UI が知らない。ワーカーの後に読み直す (Applied 後に Read を送る)。
        }
        Change::KeyPerf { keys, perf } => {
            if let Some(k) = s.keyboard.as_mut() {
                for i in keys {
                    if let Some(p) = k.perf.get_mut(i) {
                        *p = perf;
                    }
                }
            }
        }
        Change::Advanced {
            key,
            layer,
            binding,
        } => {
            if let Some(k) = s.keyboard.as_mut() {
                k.advanced.retain(|a| !(a.key == key && a.layer == layer));
                if let Some(b) = binding {
                    k.advanced.push(AdvancedKey {
                        key,
                        layer,
                        binding: b,
                    });
                }
            }
        }
        Change::Peq { band, value } => {
            if let Some(b) = s.peq.as_mut().and_then(|p| p.get_mut(band)) {
                *b = value;
            }
        }
        Change::PeqAll { bands } => {
            if s.peq.is_some() {
                s.peq = Some(bands);
            }
        }
        Change::Adaptive(curve) => {
            if let Some(m) = s.mouse.as_mut().filter(|m| m.adaptive.is_some()) {
                m.adaptive = Some(curve);
            }
        }
    }
}

// ------------------------------------------------------------------ 差分

/// プリセット適用・自動化・前回状態復元・プロファイル記録では扱わない設定か。
///
/// - `host_switch`: 適用すると意図せず別 PC へ切り替わる。
/// - `persist_*` (永続割り当て): デバイス本体に保存され全接続先に効く。
///   プリセット/自動化が毎回書き換えると、例えば戻るボタンの永続割り当てが
///   「無効」のまま固定されてボタンが効かなくなる。手動変更だけに限る。
/// - `disable_*` (キー無効化): 同じくデバイス側に残る無効化。手動変更だけ。
/// - `fn_lock_pin`: アプリ側の監視トグルで、デバイス状態ではない。
pub fn is_manual_only_setting(id: &str) -> bool {
    id == "host_switch"
        || id == "fn_lock_pin"
        || id.starts_with("persist_")
        || id.starts_with("disable_")
}

/// スリープ・接続先切替でデバイス側が既定に戻りうる揮発性設定か。
/// 起床・再接続時の復元範囲はこれ全体 (ポインタ速度・Fn 切替・
/// ボタン/キー割り当て)。手動専用設定 (永続割り当て等) は含まない。
pub fn is_volatile_setting(id: &str) -> bool {
    id == "pointer_speed" || id == "fn_swap" || id.starts_with("reprog_")
}

/// 検知に依存しない定期修復の対象か。Fn 切替は本体の Fロックキーでも
/// 変わるため定期修復では触らない (固定が有効ならドライバの監視が戻す)。
/// ポインタ速度と割り当ては本体操作では変わらない。
pub fn is_periodic_repair_setting(id: &str) -> bool {
    id == "pointer_speed" || id.starts_with("reprog_")
}

/// 定期修復で読みに行く項目。ポインタ速度は常に、割り当ては非既定の
/// ものだけ (既定の割り当てはリセット後も既定のままで、読む必要がない)。
pub fn volatile_check_ids(saved: &DeviceState) -> Vec<String> {
    let mut ids = Vec::new();
    for (id, v) in &saved.settings {
        if id == "pointer_speed" {
            ids.push(id.clone());
        } else if id.starts_with("reprog_") && v.as_choice() != 0 {
            ids.push(id.clone());
        }
    }
    ids
}

/// 復元・修復用の差分。ポインタ速度はデバイス側の量子化 (1/256) で
/// 保存値と僅かにずれることがあるため、僅差では書き直さない
/// (定期修復が同じ値を書き続けるのを防ぐ)。
fn repair_diff(caps: &Capabilities, cur: &DeviceState, saved: &DeviceState) -> Vec<Change> {
    diff_changes(caps, cur, saved)
        .into_iter()
        .filter(|c| match c {
            Change::Setting { id, value } if id == "pointer_speed" => cur
                .settings
                .get(id)
                .is_none_or(|cur_v| (cur_v.as_num() - value.as_num()).abs() > 0.01),
            _ => true,
        })
        .collect()
}

/// caps が保存済みの揮発性項目を欠いているか (睡眠中に開いて
/// コントロール一覧が取れていない等)。欠けている間は復元を消費しない。
fn volatile_restore_incomplete(caps: &Capabilities, saved: &DeviceState) -> bool {
    saved
        .settings
        .keys()
        .any(|id| is_volatile_setting(id) && caps.setting(id).is_none())
}

/// 修復の最短間隔。書き込み失敗が続くほど倍に伸ばす
/// (15/30/60/120/240/300... 秒、上限 300 秒)。
fn repair_backoff_interval(fail_streak: u32) -> Duration {
    let base = 15u64;
    let secs = base
        .checked_shl(fail_streak.min(31))
        .unwrap_or(u64::MAX)
        .min(300);
    Duration::from_secs(secs)
}

/// 同じ修復を短時間に繰り返さないための判定。書き込み失敗時は
/// 再読み込みが走り、同じ差分で無限に書き直し続けるのを防ぐ。
fn should_attempt_repair(
    last: Option<&(Instant, Vec<Change>)>,
    now: Instant,
    changes: &[Change],
    fail_streak: u32,
) -> bool {
    match last {
        Some((at, prev)) if prev.as_slice() == changes => {
            now.duration_since(*at) >= repair_backoff_interval(fail_streak)
        }
        _ => true,
    }
}

/// 書き込み失敗トーストの間引き (同一文面は 60 秒に 1 回)。
fn should_show_error_toast(
    last: Option<&(String, Instant)>,
    now: Instant,
    text: &str,
) -> bool {
    match last {
        Some((prev, at)) if prev == text => {
            now.duration_since(*at) >= Duration::from_secs(60)
        }
        _ => true,
    }
}

/// 失敗後の再読み込みの間引き (同一セッションで 15 秒に 1 回)。
fn should_read_after_error(last: Option<Instant>, now: Instant) -> bool {
    match last {
        Some(at) => now.duration_since(at) >= Duration::from_secs(15),
        None => true,
    }
}

/// 失敗ログ用の変更ラベル。Setting は設定 ID、それ以外は変更種別名。
fn change_label(change: Option<&Change>) -> String {
    match change {
        Some(Change::Setting { id, .. }) => id.clone(),
        Some(Change::Profile(_)) => "Profile".into(),
        Some(Change::ProfileName { .. }) => "ProfileName".into(),
        Some(Change::DpiStages { .. }) => "DpiStages".into(),
        Some(Change::ActiveStage(_)) => "ActiveStage".into(),
        Some(Change::Button { .. }) => "Button".into(),
        Some(Change::Macro { .. }) => "Macro".into(),
        Some(Change::Lighting { .. }) => "Lighting".into(),
        Some(Change::KeyMap { .. }) => "KeyMap".into(),
        Some(Change::KeyMapReset { .. }) => "KeyMapReset".into(),
        Some(Change::KeyPerf { .. }) => "KeyPerf".into(),
        Some(Change::Advanced { .. }) => "Advanced".into(),
        Some(Change::Peq { .. }) => "Peq".into(),
        Some(Change::PeqAll { .. }) => "PeqAll".into(),
        Some(Change::Adaptive(_)) => "Adaptive".into(),
        None => "unknown".into(),
    }
}

/// 同じ診断ログの重複を 60 秒窓で抑える状態。
#[derive(Default)]
struct DiagDedup {
    entries: std::collections::HashMap<String, DiagEntry>,
}

struct DiagEntry {
    last_at: Instant,
    suppressed: u64,
}

impl DiagDedup {
    fn new() -> Self {
        Self::default()
    }

    /// 書き出すなら Some(直前に抑えた件数)、抑えるなら None。
    fn record(&mut self, msg: &str, now: Instant) -> Option<u64> {
        if let Some(e) = self.entries.get_mut(msg) {
            if now.duration_since(e.last_at) < Duration::from_secs(60) {
                e.suppressed += 1;
                return None;
            }
            let suppressed = e.suppressed;
            e.suppressed = 0;
            e.last_at = now;
            return Some(suppressed);
        }
        self.entries.insert(
            msg.to_string(),
            DiagEntry {
                last_at: now,
                suppressed: 0,
            },
        );
        Some(0)
    }
}

static DIAG_DEDUP: std::sync::LazyLock<std::sync::Mutex<DiagDedup>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(DiagDedup::new()));

/// 診断ログ (`%APPDATA%\DeviceHub\diagnostics.log`)。起床・復元・修復・
/// 自動化の空振りなど、実機でしか起きない経路の切り分け用。
/// 60 秒以内の同一文面は件数だけ数え、次に書き出すとき件数を添える。
/// 1MB を超えたら切り捨てて書き直す。
pub fn diag_log(msg: &str) {
    let Some(base) = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    else {
        return;
    };
    let dir = base.join("DeviceHub");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("diagnostics.log");
    let suppressed = {
        let mut dedup = DIAG_DEDUP
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        dedup.record(msg, Instant::now())
    };
    let Some(suppressed) = suppressed else {
        return;
    };
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let suffix = if suppressed > 0 {
        format!(" (suppressed {suppressed} similar)")
    } else {
        String::new()
    };
    let line = format!("[{secs}] {msg}{suffix}\n");
    use std::io::Write;
    let oversized = std::fs::metadata(&path).is_ok_and(|m| m.len() > 1_000_000);
    let mut f = if oversized {
        std::fs::File::create(&path)
    } else {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
    };
    if let Ok(f) = &mut f {
        let _ = f.write_all(line.as_bytes());
    }
}

/// 前回状態の保存用に、揮発性設定 (ポインタ速度・割り当て) の希望値を守る。
/// デバイスから読んだ値は再接続直後だと既定に戻っており、そのまま保存
/// すると希望値が既定値で上書きされて復元できなくなる。
/// 希望値の更新は適用成功時 (Msg::Applied の保存) だけが行う。
fn preserve_volatile_desired(saved: Option<&DeviceState>, st: &DeviceState) -> DeviceState {
    preserve_volatile_desired_except(saved, st, None)
}

/// `except` の項目だけは新しい値を希望値として受け入れる (適用直後用)。
fn preserve_volatile_desired_except(
    saved: Option<&DeviceState>,
    st: &DeviceState,
    except: Option<&str>,
) -> DeviceState {
    let mut out = st.clone();
    if let Some(saved) = saved {
        for (id, v) in &saved.settings {
            if is_periodic_repair_setting(id) && except != Some(id.as_str()) {
                out.settings.insert(id.clone(), v.clone());
            }
        }
    }
    out
}

/// 起床復元の絞り込み。戻り値は (wake_restore を保留し続けるか, 適用する変更)。
/// - 保留なし: そのまま。
/// - まだ寝ている読み (部分的な読み): 保留を続け、適用しない。
/// - 起きている読み: 揮発性設定全体 (ポインタ速度・Fn 切替・割り当て)
///   に絞って消費する。以前はポインタ速度だけだったため、接続先切替や
///   スリープ復帰でボタン割り当て・Fn 切替が戻らなかった。
fn wake_restore_filter(
    pending: bool,
    asleep: bool,
    mut restore: Vec<Change>,
) -> (bool, Vec<Change>) {
    if !pending {
        return (false, restore);
    }
    if asleep {
        return (true, Vec::new());
    }
    restore.retain(|c| {
        matches!(c, Change::Setting { id, .. } if is_volatile_setting(id))
    });
    (false, restore)
}

/// 変更列から手動専用設定を取り除く (旧プロファイルの適用時など)。
pub fn strip_manual_only(changes: Vec<Change>) -> Vec<Change> {
    changes
        .into_iter()
        .filter(|c| !matches!(c, Change::Setting { id, .. } if is_manual_only_setting(id)))
        .collect()
}

/// `cur` を `target` に揃えるための Change 列 (caps の範囲内だけ)。
/// 元に戻す / やり直し、プリセットの適用、ファイルからの読み込みで共用する。
pub fn diff_changes(caps: &Capabilities, cur: &DeviceState, target: &DeviceState) -> Vec<Change> {
    let mut out: Vec<Change> = vec![];
    for (id, v) in &target.settings {
        // 手動専用設定 (接続先・永続割り当て・キー無効化等) は差分適用では
        // 絶対に扱わない (is_manual_only_setting 参照)。
        if is_manual_only_setting(id) {
            continue;
        }
        let Some(spec) = caps.setting(id) else { continue };
        // 選択式の設定は、選択肢に無い値を書き戻さない。保存済み状態に
        // 混入した壊れた値 (読み違いの化石など) が復元で実機へ戻るのを防ぐ。
        if let SettingKind::Choice { options } = &spec.kind {
            if !options.iter().any(|o| o.value == v.as_choice()) {
                continue;
            }
        }
        if cur.settings.get(id) != Some(v) {
            out.push(Change::Setting {
                id: id.clone(),
                value: v.clone(),
            });
        }
    }
    if let (Some(t), Some(c), Some(mc)) = (&target.mouse, &cur.mouse, &caps.mouse) {
        if (t.stages != c.stages || t.active_stage != c.active_stage)
            && !t.stages.is_empty()
            && t.stages.len() <= mc.max_stages
        {
            if t.stages == c.stages {
                out.push(Change::ActiveStage(t.active_stage));
            } else {
                out.push(Change::DpiStages {
                    stages: t.stages.clone(),
                    active: t.active_stage,
                });
            }
        }
        for (i, b) in t.buttons.iter().enumerate().take(mc.buttons.len()) {
            if c.buttons.get(i) != Some(b) {
                out.push(Change::Button {
                    slot: i,
                    action: b.clone(),
                });
            }
        }
        for (i, d) in t.macros.iter().enumerate() {
            if i < c.macros.len() && c.macros.get(i) != Some(d) {
                out.push(Change::Macro {
                    slot: i,
                    def: d.clone(),
                });
            }
        }
    }
    if let (Some(t), Some(c), Some(kc)) = (&target.keyboard, &cur.keyboard, &caps.keyboard) {
        for (l, layer) in t.keymap.iter().enumerate().take(kc.layers.len()) {
            for (i, a) in layer.iter().enumerate().take(kc.layout.len()) {
                if c.keymap.get(l).and_then(|x| x.get(i)) != Some(a) {
                    out.push(Change::KeyMap {
                        layer: l as u8,
                        key: i,
                        action: *a,
                    });
                }
            }
        }
        // 同じ設定のキーはまとめて 1 件にする (書き込み回数を減らす)。
        let mut groups: Vec<(KeyPerf, Vec<usize>)> = vec![];
        for (i, pf) in t.perf.iter().enumerate().take(kc.layout.len()) {
            if c.perf.get(i) != Some(pf) {
                match groups.iter_mut().find(|g| g.0 == *pf) {
                    Some(g) => g.1.push(i),
                    None => groups.push((*pf, vec![i])),
                }
            }
        }
        for (pf, keys) in groups {
            out.push(Change::KeyPerf { keys, perf: pf });
        }
        for a in &c.advanced {
            if !t
                .advanced
                .iter()
                .any(|b| b.key == a.key && b.layer == a.layer)
            {
                out.push(Change::Advanced {
                    key: a.key,
                    layer: a.layer,
                    binding: None,
                });
            }
        }
        for a in &t.advanced {
            if !c.advanced.contains(a) {
                out.push(Change::Advanced {
                    key: a.key,
                    layer: a.layer,
                    binding: Some(a.binding.clone()),
                });
            }
        }
        for (i, d) in t.macros.iter().enumerate() {
            if i < c.macros.len() && c.macros.get(i) != Some(d) {
                out.push(Change::Macro {
                    slot: i,
                    def: d.clone(),
                });
            }
        }
    }
    for (a, l) in &target.lighting {
        if caps.lighting.iter().any(|x| x.id == *a) && cur.lighting.get(a) != Some(l) {
            out.push(Change::Lighting {
                area: *a,
                state: l.clone(),
            });
        }
    }
    if let (Some(t), Some(c), Some(pc)) = (&target.peq, &cur.peq, &caps.peq) {
        if t != c && t.len() == pc.bands as usize {
            out.push(Change::PeqAll { bands: t.clone() });
        }
    }
    if let (Some(t), Some(c), Some(_)) = (
        target.mouse.as_ref().and_then(|m| m.adaptive.as_ref()),
        cur.mouse.as_ref().and_then(|m| m.adaptive.as_ref()),
        caps.mouse.as_ref().and_then(|m| m.adaptive_dpi.as_ref()),
    ) {
        if t != c {
            out.push(Change::Adaptive(t.clone()));
        }
    }
    // 構成の切替自体はここでは出さない — `Job::Profile` で切替+再読をひとまとめにする。
    // (切替前の差分を切替後の構成へ書かないため)。名前だけは通常の書き込みで戻せる。
    if caps.profiles.as_ref().is_some_and(|pc| pc.renamable) {
        for (i, n) in target.profile.names.iter().enumerate() {
            if cur.profile.names.get(i) != Some(n) {
                out.push(Change::ProfileName {
                    index: i as u8,
                    name: n.clone(),
                });
            }
        }
    }
    out
}

/// 現在の `DeviceState` 全体を `Change` 列にする (プロファイルの「今の状態を記録」)。
/// キーマップ・ボタン・マクロ・高度キーは含まない — 全書き換えは書き込み数が
/// 多く EEPROM も摩耗するので、スカラー設定・DPI・性能・ライティング・EQ に絞る。
pub fn snapshot_changes(caps: &Capabilities, st: &DeviceState) -> Vec<Change> {
    let mut out = vec![];
    for (id, v) in &st.settings {
        if is_manual_only_setting(id) {
            continue;
        }
        if caps.setting(id).is_some() {
            out.push(Change::Setting {
                id: id.clone(),
                value: v.clone(),
            });
        }
    }
    if let (Some(m), Some(mc)) = (&st.mouse, &caps.mouse) {
        if !m.stages.is_empty() && m.stages.len() <= mc.max_stages {
            out.push(Change::DpiStages {
                stages: m.stages.clone(),
                active: m.active_stage,
            });
        }
    }
    if let (Some(k), Some(kc)) = (&st.keyboard, &caps.keyboard) {
        // 同じ設定のキーはまとめて 1 件にする (diff_changes と同じく)。
        let mut groups: Vec<(devhub_core::KeyPerf, Vec<usize>)> = vec![];
        for (i, pf) in k.perf.iter().enumerate().take(kc.layout.len()) {
            match groups.iter_mut().find(|g| g.0 == *pf) {
                Some(g) => g.1.push(i),
                None => groups.push((*pf, vec![i])),
            }
        }
        for (perf, keys) in groups {
            out.push(Change::KeyPerf { keys, perf });
        }
    }
    for (a, l) in &st.lighting {
        if caps.lighting.iter().any(|x| x.id == *a) {
            out.push(Change::Lighting {
                area: *a,
                state: l.clone(),
            });
        }
    }
    if let (Some(t), Some(pc)) = (&st.peq, &caps.peq) {
        if t.len() == pc.bands as usize {
            out.push(Change::PeqAll { bands: t.clone() });
        }
    }
    if let (Some(t), Some(_)) = (
        st.mouse.as_ref().and_then(|m| m.adaptive.as_ref()),
        caps.mouse.as_ref().and_then(|m| m.adaptive_dpi.as_ref()),
    ) {
        out.push(Change::Adaptive(t.clone()));
    }
    out
}

/// 読み込んだ `DeviceState` (プリセット/エクスポート JSON) がこのデバイスに適用できるか。
/// `Err` = 別機種向けなどで適用不可。`Ok(Some(msg))` = 警告付きで適用できる。
pub fn state_compatible(caps: &Capabilities, st: &DeviceState) -> Result<Option<String>, String> {
    if st.keyboard.is_some() && caps.keyboard.is_none() {
        return Err("キーボード向けの設定ファイルです".into());
    }
    if st.mouse.is_some() && caps.mouse.is_none() {
        return Err("マウス向けの設定ファイルです".into());
    }
    if let Some(bands) = &st.peq {
        match &caps.peq {
            Some(pc) if bands.len() == pc.bands as usize => {}
            Some(_) => return Err("EQ のバンド数が合いません".into()),
            None => return Err("EQ 対応デバイスの設定ファイルです".into()),
        }
    }
    // そのままでは使えない項目を数える (diff_changes が実際に落とす分)。
    let mut ignored = 0usize;
    for id in st.settings.keys() {
        if caps.setting(id).is_none() {
            ignored += 1;
        }
    }
    for a in st.lighting.keys() {
        if !caps.lighting.iter().any(|x| x.id == *a) {
            ignored += 1;
        }
    }
    if let (Some(k), Some(kc)) = (&st.keyboard, &caps.keyboard) {
        ignored += k.keymap.len().saturating_sub(kc.layers.len()) * kc.layout.len();
        for layer in k.keymap.iter().take(kc.layers.len()) {
            ignored += layer.len().saturating_sub(kc.layout.len());
        }
    }
    if ignored > 0 {
        Ok(Some(format!("{ignored} 件の未対応設定は無視されます")))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod worker_queue_tests {
    use super::*;

    fn band(gain_db: f32) -> PeqBand {
        PeqBand {
            freq: 1000,
            q: 1.,
            gain: gain_db,
            filter: PeqFilter::Peak,
        }
    }

    #[test]
    fn one_band_edit_preserves_the_rest_of_a_queued_eq_preset() {
        let (jobs, skipped) = coalesce_jobs([
            Job::Apply(Change::PeqAll {
                bands: vec![band(3.), band(5.)],
            }),
            Job::Apply(Change::Peq {
                band: 0,
                value: band(7.),
            }),
        ]);
        assert_eq!(skipped, 0);
        assert!(matches!(jobs.as_slice(), [
            Job::Apply(Change::PeqAll { bands }),
            Job::Apply(Change::Peq { band: 0, value }),
        ] if bands[1].gain == 5. && value.gain == 7.));
    }

    #[test]
    fn consecutive_writes_are_coalesced_without_crossing_read_or_profile_switch() {
        let stage = |i| Job::Apply(Change::ActiveStage(i));
        let (jobs, skipped) = coalesce_jobs([
            stage(0),
            stage(1),
            Job::Read { gen: 0 },
            stage(2),
            Job::Apply(Change::Profile(1)),
            stage(3),
        ]);
        assert_eq!(skipped, 1);
        assert!(matches!(
            jobs.as_slice(),
            [
                Job::Apply(Change::ActiveStage(1)),
                Job::Read { gen: 0 },
                Job::Apply(Change::ActiveStage(2)),
                Job::Apply(Change::Profile(1)),
                Job::Apply(Change::ActiveStage(3)),
            ]
        ));
    }

    #[test]
    fn assignment_message_uses_caps_labels() {
        let caps = Capabilities {
            settings: vec![SettingSpec::choice(
                "reprog_00d4",
                section::KEYBOARD,
                "検索キー",
                vec![
                    ChoiceOpt::new(0, "既定"),
                    ChoiceOpt::new(-1, "無効"),
                    ChoiceOpt::new(0x00B3, "再生/一時停止"),
                ],
            )],
            actions: vec![],
            profiles: None,
            mouse: None,
            keyboard: None,
            lighting: vec![],
            battery: false,
            lock_keys: false,
            peq: None,
            firmware_feed: None,
        };
        assert_eq!(
            assignment_applied_message(Some(&caps), "reprog_00d4", 0x00B3),
            "割り当てを適用しました: 検索キー → 再生/一時停止"
        );
        assert_eq!(
            assignment_applied_message(Some(&caps), "reprog_00d4", 0),
            "割り当てを適用しました: 検索キー → 既定"
        );
        // 選択肢に無い値・caps 無しは引けた範囲/汎用文面に倒す。
        assert_eq!(
            assignment_applied_message(Some(&caps), "reprog_00d4", 0x9999),
            "割り当てを適用しました: 検索キー"
        );
        assert_eq!(
            assignment_applied_message(None, "reprog_00d4", 0),
            "割り当てを適用しました"
        );
    }

    #[test]
    fn direct_drive_frames_respect_stop_and_coalesce_within_a_run() {
        let frame = |i| Job::DirectDrive {
            cells: [(i, Rgb::new(0, 0, 0))].into(),
        };
        let (jobs, skipped) = coalesce_jobs([frame(0), frame(1), Job::DdStop, frame(2)]);
        assert_eq!(skipped, 0);
        assert!(matches!(jobs.as_slice(), [
            Job::DirectDrive { cells: before }, Job::DdStop, Job::DirectDrive { cells: after },
        ] if before.contains_key(&1) && after.contains_key(&2)));
    }

    #[test]
    fn profile_switch_job_is_never_coalesced_into_writes() {
        // 構成切替は専用ジョブ — 直前・直後の書き込みと間引きで混ざらない。
        let stage = |i| Job::Apply(Change::ActiveStage(i));
        let (jobs, skipped) = coalesce_jobs([stage(0), Job::Profile { profile: 2, gen: 0 }, stage(1)]);
        assert_eq!(skipped, 0);
        assert!(matches!(
            jobs.as_slice(),
            [
                Job::Apply(Change::ActiveStage(0)),
                Job::Profile { profile: 2, gen: 0 },
                Job::Apply(Change::ActiveStage(1)),
            ]
        ));
    }

    fn demo_kb() -> (Arc<dyn DeviceDriver>, Capabilities, DeviceState) {
        let hub = devhub_core::demo::DemoHub::new();
        let dev = hub
            .scan()
            .unwrap()
            .into_iter()
            .find(|d| d.kind == DeviceKind::Keyboard)
            .unwrap();
        let driver = hub.driver(&dev.id).unwrap();
        let caps = driver.caps();
        let state = driver.read().unwrap();
        (driver, caps, state)
    }

    #[test]
    fn demo_keeps_settings_separate_per_profile() {
        // 構成ごとに中身が分かれる (実機と同じ) — P1 への undo が P2 を壊さないための前提。
        let (driver, _, _) = demo_kb();
        driver
            .apply(&Change::KeyMap {
                layer: 0,
                key: 0,
                action: KeyAction::Code(0x1234),
            })
            .unwrap();
        driver.apply(&Change::Profile(1)).unwrap();
        let p1 = driver.read().unwrap();
        assert_eq!(p1.profile.active, 1);
        assert_ne!(
            p1.keyboard.as_ref().unwrap().keymap[0][0],
            KeyAction::Code(0x1234),
            "構成 1 に構成 0 の変更が漏れている"
        );
        driver.apply(&Change::Profile(0)).unwrap();
        let p0 = driver.read().unwrap();
        assert_eq!(
            p0.keyboard.as_ref().unwrap().keymap[0][0],
            KeyAction::Code(0x1234),
            "構成 0 の変更が失われた"
        );
    }

    #[test]
    fn profile_switch_blocks_edits_until_the_reread_lands() {
        let backend: Arc<dyn HubBackend> = Arc::new(devhub_core::demo::DemoHub::new());
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<Msg>();
        let mut hub = Hub::new(backend, tx);
        hub.scan();
        let mut kb = None;
        let t = std::time::Instant::now();
        while kb.is_none() && t.elapsed() < Duration::from_secs(3) {
            match rx.try_recv() {
                Ok(m) => {
                    if let Msg::Scanned { res: Ok(ds), .. } = &m {
                        kb = ds
                            .iter()
                            .find(|d| d.kind == DeviceKind::Keyboard)
                            .map(|d| d.id.clone());
                    }
                    hub.handle(m);
                }
                _ => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        let id = kb.expect("demo keyboard");
        hub.open(&id, false);
        assert!(drain_until(
            &mut hub,
            &mut rx,
            Duration::from_secs(5),
            |h| h.session(&id).is_some_and(|s| s.ready())
        ));

        // 構成切替を送る → 切替+再読が終わるまで editing 不可・state は旧構成のまま。
        hub.apply(&id, Change::Profile(1));
        assert!(hub.session(&id).unwrap().switching_profile);
        assert_eq!(
            hub.session(&id)
                .unwrap()
                .state
                .as_ref()
                .unwrap()
                .profile
                .active,
            0
        );
        let pending = hub.session(&id).unwrap().pending;
        hub.apply(
            &id,
            Change::ProfileName {
                index: 0,
                name: "x".into(),
            },
        );
        assert_eq!(
            hub.session(&id).unwrap().pending,
            pending,
            "切替中の編集がワーカーへ流れた"
        );
        assert!(drain_until(
            &mut hub,
            &mut rx,
            Duration::from_secs(5),
            |h| {
                h.session(&id).is_some_and(|s| {
                    !s.switching_profile
                        && s.state.as_ref().is_some_and(|st| st.profile.active == 1)
                })
            }
        ));
    }

    fn drain_until(
        hub: &mut Hub,
        rx: &mut futures::channel::mpsc::UnboundedReceiver<Msg>,
        wait: Duration,
        pred: impl Fn(&Hub) -> bool,
    ) -> bool {
        let t = std::time::Instant::now();
        while t.elapsed() < wait {
            match rx.try_recv() {
                Ok(m) => {
                    hub.handle(m);
                }
                _ => std::thread::sleep(Duration::from_millis(5)),
            }
            if pred(hub) {
                return true;
            }
        }
        false
    }

    #[test]
    fn diff_changes_never_emits_unlisted_choice_values() {
        let (_, caps, cur) = demo_kb();
        // 選択肢のある設定を 1 つ拾う。
        let (sid, valid) = caps
            .settings
            .iter()
            .find_map(|sp| match &sp.kind {
                SettingKind::Choice { options } if options.len() >= 2 => {
                    Some((sp.id.clone(), options[1].value))
                }
                _ => None,
            })
            .expect("demo caps に選択式の設定があるはず");
        // 選択肢に無い値 (壊れた保存の化石) は差分に出さない。
        let mut target = cur.clone();
        target
            .settings
            .insert(sid.clone(), SettingValue::Choice(987_654));
        let changes = diff_changes(&caps, &cur, &target);
        assert!(
            !changes
                .iter()
                .any(|c| matches!(c, Change::Setting { id, .. } if *id == sid)),
            "選択肢に無い値が差分に出た"
        );
        // 選択肢にある値なら通常どおり差分に出る。
        let mut target = cur.clone();
        target
            .settings
            .insert(sid.clone(), SettingValue::Choice(valid));
        if cur.settings.get(&sid) != target.settings.get(&sid) {
            let changes = diff_changes(&caps, &cur, &target);
            assert!(
                changes
                    .iter()
                    .any(|c| matches!(c, Change::Setting { id, .. } if *id == sid)),
                "選択肢にある値が差分に出ない"
            );
        }
    }

    #[test]
    fn preserve_volatile_desired_keeps_saved_pointer_speed() {
        let (_, _, cur) = demo_kb();
        let mut saved = cur.clone();
        saved
            .settings
            .insert("pointer_speed".into(), SettingValue::Num(3.0));
        // 再接続直後の読みは既定値 (1.0)。保存では希望値 3.0 を守る。
        let mut read = cur.clone();
        read.settings
            .insert("pointer_speed".into(), SettingValue::Num(1.0));
        let out = preserve_volatile_desired(Some(&saved), &read);
        assert_eq!(out.settings["pointer_speed"].as_num(), 3.0);
        // 保存が無い初回は読み取り値をそのまま保存する。
        let out = preserve_volatile_desired(None, &read);
        assert_eq!(out.settings["pointer_speed"].as_num(), 1.0);
        // 保存にポインタ速度が無い場合も読み取り値を使う。
        let mut saved_no_speed = cur.clone();
        saved_no_speed.settings.remove("pointer_speed");
        let out = preserve_volatile_desired(Some(&saved_no_speed), &read);
        assert_eq!(out.settings["pointer_speed"].as_num(), 1.0);
    }

    #[test]
    fn wake_restore_filter_keeps_pending_while_asleep() {
        let speed = Change::Setting {
            id: "pointer_speed".into(),
            value: SettingValue::Num(3.0),
        };
        let button = Change::Setting {
            id: "reprog_0053".into(),
            value: SettingValue::Choice(0x0056),
        };
        // 保留なし: そのまま通す。
        let (pending, out) = wake_restore_filter(false, false, vec![speed.clone(), button.clone()]);
        assert!(!pending);
        assert_eq!(out.len(), 2);
        // 寝ている間の部分的な読みでは消費せず、適用もしない。
        let (pending, out) = wake_restore_filter(true, true, vec![speed.clone()]);
        assert!(pending);
        assert!(out.is_empty());
        // 起きた後の読みで揮発性項目全体 (速度・割り当て) を消費する。
        let (pending, out) = wake_restore_filter(true, false, vec![speed, button]);
        assert!(!pending);
        assert_eq!(out.len(), 2);
        // 揮発性でない項目 (永続割り当て等) は起床復元に含めない。
        let persist = Change::Setting {
            id: "persist_0053".into(),
            value: SettingValue::Choice(-1),
        };
        let fnswap = Change::Setting {
            id: "fn_swap".into(),
            value: SettingValue::Bool(true),
        };
        let (pending, out) = wake_restore_filter(true, false, vec![persist, fnswap]);
        assert!(!pending);
        assert_eq!(out.len(), 1);
        assert!(matches!(&out[0], Change::Setting { id, .. } if id == "fn_swap"));
    }

    #[test]
    fn diff_changes_emits_profile_names_but_never_a_switch() {
        let (_, caps, cur) = demo_kb();
        let mut target = cur.clone();
        target.profile.names = vec!["A".into(), "B".into(), "C".into(), "D".into()];
        target.profile.active = 2;
        let changes = diff_changes(&caps, &cur, &target);
        assert!(
            changes.iter().all(|c| !matches!(c, Change::Profile(_))),
            "構成切替が差分として出た — 切替前の差分を切替後の構成へ書いてしまう"
        );
        assert_eq!(
            changes
                .iter()
                .filter(|c| matches!(c, Change::ProfileName { .. }))
                .count(),
            4,
            "プロファイル名の差分が出ていない"
        );
    }

    #[test]
    fn state_replays_writes_issued_after_the_read_started() {
        // 読み込みの発行より後に投入した変更は、古い State 着信で巻き戻されない。
        let backend: Arc<dyn HubBackend> = Arc::new(devhub_core::demo::DemoHub::new());
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<Msg>();
        let mut hub = Hub::new(backend, tx);
        hub.scan();
        let mut kb = None;
        let t = std::time::Instant::now();
        while kb.is_none() && t.elapsed() < Duration::from_secs(3) {
            if let Ok(m) = rx.try_recv() {
                if let Msg::Scanned { res: Ok(ds), .. } = &m {
                    kb = ds
                        .iter()
                        .find(|d| d.kind == DeviceKind::Keyboard)
                        .map(|d| d.id.clone());
                }
                hub.handle(m);
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let id = kb.expect("demo keyboard");
        hub.open(&id, false);
        assert!(drain_until(
            &mut hub,
            &mut rx,
            Duration::from_secs(5),
            |h| h.session(&id).is_some_and(|s| s.ready())
        ));

        // 変更前の状態 (読み込みがこの値を返したとする)。
        let stale = hub.backend.driver(&id).unwrap().read().unwrap();
        hub.apply(
            &id,
            Change::ProfileName {
                index: 0,
                name: "RENAMED".into(),
            },
        );
        // 古い読み出しが届いても、確定待ちの変更は維持される
        // (gen=0 は変更の投入より前に発行された読み込みの応答)。
        hub.handle(Msg::State {
            id: id.clone(),
            gen: 0,
            state: Box::new(stale),
        });
        assert_eq!(
            hub.session(&id)
                .unwrap()
                .state
                .as_ref()
                .unwrap()
                .profile
                .names[0],
            "RENAMED"
        );
        // 確定したあとに届く新しい読み出しはそのまま反映される。
        drain_until(&mut hub, &mut rx, Duration::from_secs(5), |h| {
            h.session(&id).is_some_and(|s| s.pending_changes.is_empty())
        });
    }

    #[test]
    fn late_read_response_after_newer_read_keeps_edit() {
        // 読込 A → 編集 → 読込 B の順に発行したあと、A の遅い応答が届いても
        // 編集済み表示を巻き戻さない (世代は応答が持つため、B の発行で
        // 進んだ read_seq に左右されない)。
        let backend: Arc<dyn HubBackend> = Arc::new(devhub_core::demo::DemoHub::new());
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<Msg>();
        let mut hub = Hub::new(backend, tx);
        hub.scan();
        let mut kb = None;
        let t = std::time::Instant::now();
        while kb.is_none() && t.elapsed() < Duration::from_secs(3) {
            if let Ok(m) = rx.try_recv() {
                if let Msg::Scanned { res: Ok(ds), .. } = &m {
                    kb = ds
                        .iter()
                        .find(|d| d.kind == DeviceKind::Keyboard)
                        .map(|d| d.id.clone());
                }
                hub.handle(m);
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        let id = kb.expect("demo keyboard");
        hub.open(&id, false);
        assert!(drain_until(
            &mut hub,
            &mut rx,
            Duration::from_secs(5),
            |h| h.session(&id).is_some_and(|s| s.ready())
        ));

        // 読込 A を発行 (gen=0) → 変更を投入 → 読込 B を発行 (gen=1)。
        hub.reload(&id);
        let stale = hub.backend.driver(&id).unwrap().read().unwrap();
        hub.apply(
            &id,
            Change::ProfileName {
                index: 0,
                name: "RENAMED".into(),
            },
        );
        hub.reload(&id);

        // A の遅い応答 (gen=0) が届く — 変更は確定待ちなので重ねて維持。
        hub.handle(Msg::State {
            id: id.clone(),
            gen: 0,
            state: Box::new(stale),
        });
        assert_eq!(
            hub.session(&id)
                .unwrap()
                .state
                .as_ref()
                .unwrap()
                .profile
                .names[0],
            "RENAMED",
            "古い読み込み応答で確定待ちの編集が巻き戻った"
        );
        drain_until(&mut hub, &mut rx, Duration::from_secs(5), |h| {
            h.session(&id).is_some_and(|s| s.pending_changes.is_empty())
        });
        assert_eq!(
            hub.session(&id)
                .unwrap()
                .state
                .as_ref()
                .unwrap()
                .profile
                .names[0],
            "RENAMED"
        );
    }

    #[test]
    fn state_compatible_rejects_other_devices_and_flags_unknown_keys() {
        let (_, caps, st) = demo_kb();
        // キーボードの状態をマウス caps へ → 適用不可。
        let mouse_caps = devhub_core::demo::mouse_caps(false, false);
        assert!(state_compatible(&mouse_caps, &st).is_err());
        // 同じ caps → そのまま使える。
        assert_eq!(state_compatible(&caps, &st).unwrap(), None);
        // 不明な設定 id は警告 (無視される) として数える。
        let mut extra = st.clone();
        extra
            .settings
            .insert("nonexistent".into(), SettingValue::Bool(true));
        assert!(matches!(state_compatible(&caps, &extra), Ok(Some(_))));
        // EQ 非対応デバイスへ EQ データ → 適用不可。
        let mut peq = st.clone();
        peq.peq = Some(vec![PeqBand {
            freq: 1000,
            q: 1.,
            gain: 0.,
            filter: PeqFilter::Peak,
        }]);
        assert!(state_compatible(&caps, &peq).is_err());
    }

    #[test]
    fn host_follow_targets_selects_keyboards_from_mouse_only() {
        let mk = |id: &str, kind: DeviceKind| DeviceInfo {
            id: DeviceId(id.into()),
            kind,
            name: id.into(),
            vendor: "Logitech".into(),
            model: id.into(),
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
        };
        let devs = vec![
            mk("mouse", DeviceKind::Mouse),
            mk("kb1", DeviceKind::Keyboard),
            mk("kb2", DeviceKind::Keyboard),
            mk("other", DeviceKind::Other),
        ];
        // OFF なら空。
        assert!(host_follow_targets(false, &DeviceId("mouse".into()), &devs).is_empty());
        // ON でマウス発ならキーボードだけ。
        assert_eq!(
            host_follow_targets(true, &DeviceId("mouse".into()), &devs),
            vec![DeviceId("kb1".into()), DeviceId("kb2".into())]
        );
        // キーボード発ではマウス等を動かさない。
        assert!(host_follow_targets(true, &DeviceId("kb1".into()), &devs).is_empty());
        // 未知のソース ID も空。
        assert!(host_follow_targets(true, &DeviceId("missing".into()), &devs).is_empty());
    }

    #[test]
    fn manual_only_settings_are_excluded_from_diff_and_snapshot() {
        // 永続割り当て・キー無効化・接続先はプリセット/自動化/復元で
        // 書き換えない (戻るボタンが「無効」で固定される事故の防止)。
        for id in [
            "host_switch",
            "persist_0053",
            "disable_caps",
            "fn_lock_pin",
        ] {
            assert!(is_manual_only_setting(id), "{id}");
        }
        for id in ["reprog_0053", "pointer_speed", "fn_swap"] {
            assert!(!is_manual_only_setting(id), "{id}");
        }
        let (_, mut caps, st) = demo_kb();
        // caps に persist_0053 を足しても diff/snapshot に出ないこと。
        caps.settings.push(devhub_core::SettingSpec::choice(
            "persist_0053",
            devhub_core::section::CLICK,
            "戻るボタンの永続割り当て",
            vec![
                devhub_core::ChoiceOpt::new(0, "既定"),
                devhub_core::ChoiceOpt::new(-1, "無効"),
            ],
        ));
        let mut target = st.clone();
        target
            .settings
            .insert("persist_0053".into(), SettingValue::Choice(-1));
        let mut cur = st;
        cur.settings
            .insert("persist_0053".into(), SettingValue::Choice(0));
        assert!(
            !diff_changes(&caps, &cur, &target)
                .iter()
                .any(|c| matches!(c, Change::Setting { id, .. } if id == "persist_0053"))
        );
        assert!(
            !snapshot_changes(&caps, &target)
                .iter()
                .any(|c| matches!(c, Change::Setting { id, .. } if id == "persist_0053"))
        );
        // 旧プロファイルに混入していても適用前に落とせること。
        let stripped = strip_manual_only(vec![
            Change::Setting {
                id: "persist_0053".into(),
                value: SettingValue::Choice(-1),
            },
            Change::Setting {
                id: "reprog_0053".into(),
                value: SettingValue::Choice(0),
            },
        ]);
        assert_eq!(stripped.len(), 1);
    }

    #[test]
    fn volatile_check_ids_only_pointer_and_nondefault_assignments() {
        let (_, _, mut st) = demo_kb();
        st.settings
            .insert("pointer_speed".into(), SettingValue::Num(3.0));
        st.settings
            .insert("reprog_0053".into(), SettingValue::Choice(0x800d));
        st.settings
            .insert("reprog_0056".into(), SettingValue::Choice(0));
        st.settings
            .insert("fn_swap".into(), SettingValue::Bool(true));
        st.settings
            .insert("persist_0053".into(), SettingValue::Choice(-1));
        let ids = volatile_check_ids(&st);
        assert!(ids.contains(&"pointer_speed".to_string()));
        assert!(ids.contains(&"reprog_0053".to_string()));
        assert!(!ids.contains(&"reprog_0056".to_string()));
        assert!(!ids.contains(&"fn_swap".to_string()));
        assert!(!ids.contains(&"persist_0053".to_string()));
    }

    #[test]
    fn repair_throttle_blocks_same_changes_for_15s() {
        let changes = vec![Change::Setting {
            id: "pointer_speed".into(),
            value: SettingValue::Num(3.0),
        }];
        let t0 = Instant::now();
        let last = (t0, changes.clone());
        assert!(!should_attempt_repair(
            Some(&last),
            t0 + Duration::from_secs(5),
            &changes,
            0
        ));
        assert!(should_attempt_repair(
            Some(&last),
            t0 + Duration::from_secs(16),
            &changes,
            0
        ));
        // 別の変更列はすぐ試せる。
        let other = vec![Change::Setting {
            id: "reprog_0053".into(),
            value: SettingValue::Choice(0x800d),
        }];
        assert!(should_attempt_repair(Some(&last), t0, &other, 3));
        assert!(should_attempt_repair(None, t0, &changes, 3));
    }

    #[test]
    fn repair_throttle_backs_off_with_failure_streak() {
        let secs: Vec<u64> = (0..=7)
            .map(|n| repair_backoff_interval(n).as_secs())
            .collect();
        assert_eq!(secs, vec![15, 30, 60, 120, 240, 300, 300, 300]);
        let changes = vec![Change::Setting {
            id: "pointer_speed".into(),
            value: SettingValue::Num(3.0),
        }];
        let t0 = Instant::now();
        let last = (t0, changes.clone());
        assert!(!should_attempt_repair(
            Some(&last),
            t0 + Duration::from_secs(20),
            &changes,
            1
        ));
        assert!(should_attempt_repair(
            Some(&last),
            t0 + Duration::from_secs(30),
            &changes,
            1
        ));
        assert!(!should_attempt_repair(
            Some(&last),
            t0 + Duration::from_secs(100),
            &changes,
            3
        ));
        assert!(should_attempt_repair(
            Some(&last),
            t0 + Duration::from_secs(120),
            &changes,
            3
        ));
    }

    #[test]
    fn error_toast_and_error_read_are_throttled_per_session() {
        let text = "書き込みに失敗: 応答エラー";
        let t0 = Instant::now();
        assert!(should_show_error_toast(None, t0, text));
        let last = (text.to_string(), t0);
        assert!(!should_show_error_toast(
            Some(&last),
            t0 + Duration::from_secs(59),
            text
        ));
        assert!(should_show_error_toast(
            Some(&last),
            t0 + Duration::from_secs(60),
            text
        ));
        // 別のエラー文面はすぐ出せる。
        assert!(should_show_error_toast(
            Some(&last),
            t0 + Duration::from_secs(1),
            "書き込みに失敗: 別のエラー"
        ));
        assert!(should_read_after_error(None, t0));
        assert!(!should_read_after_error(
            Some(t0),
            t0 + Duration::from_secs(14)
        ));
        assert!(should_read_after_error(
            Some(t0),
            t0 + Duration::from_secs(15)
        ));
    }

    #[test]
    fn apply_failure_label_uses_setting_id_or_change_kind() {
        assert_eq!(
            change_label(Some(&Change::Setting {
                id: "pointer_speed".into(),
                value: SettingValue::Num(2.0),
            })),
            "pointer_speed"
        );
        assert_eq!(change_label(Some(&Change::Profile(1))), "Profile");
        assert_eq!(change_label(Some(&Change::KeyMapReset { layer: 0 })), "KeyMapReset");
        assert_eq!(change_label(None), "unknown");
    }

    #[test]
    fn diag_dedup_suppresses_same_message_within_60s_and_reports_count() {
        let t0 = Instant::now();
        let mut d = DiagDedup::new();
        assert_eq!(d.record("restore x", t0), Some(0));
        for i in 1..=3 {
            assert_eq!(d.record("restore x", t0 + Duration::from_secs(i)), None);
        }
        assert_eq!(
            d.record("restore x", t0 + Duration::from_secs(60)),
            Some(3)
        );
        // 窓が過ぎた直後は件数 0 で書き出す。
        assert_eq!(
            d.record("restore x", t0 + Duration::from_secs(121)),
            Some(0)
        );
        // 別メッセージは即書き出し、前の抑止件数は持ち越さない。
        assert_eq!(
            d.record("other", t0 + Duration::from_secs(122)),
            Some(0)
        );
        // 同じ文面の重複は別メッセージを挟んでも 60 秒窓で抑える。
        let t1 = t0 + Duration::from_secs(200);
        assert_eq!(d.record("mix", t1), Some(0));
        assert_eq!(d.record("other", t1 + Duration::from_secs(1)), Some(0));
        assert_eq!(d.record("mix", t1 + Duration::from_secs(2)), None);
        assert_eq!(d.record("mix", t1 + Duration::from_secs(3)), None);
        assert_eq!(
            d.record("mix", t1 + Duration::from_secs(60)),
            Some(2)
        );
    }

    #[test]
    fn preserve_volatile_keeps_assignment_desired() {
        let (_, _, cur) = demo_kb();
        let mut saved = cur.clone();
        saved
            .settings
            .insert("reprog_0053".into(), SettingValue::Choice(0x800d));
        // 再接続直後の読みは既定 (0)。保存では希望値を守る。
        let mut read = cur.clone();
        read.settings
            .insert("reprog_0053".into(), SettingValue::Choice(0));
        let out = preserve_volatile_desired(Some(&saved), &read);
        assert_eq!(out.settings["reprog_0053"].as_choice(), 0x800d);
        // 適用直後の項目だけは新しい値を受け入れる。
        let out = preserve_volatile_desired_except(
            Some(&saved),
            &read,
            Some("reprog_0053"),
        );
        assert_eq!(out.settings["reprog_0053"].as_choice(), 0);
    }

    #[test]
    fn diff_changes_never_emits_host_switch() {
        let (_, caps, st) = demo_kb();
        assert!(caps.setting("host_switch").is_some());
        let mut target = st.clone();
        target
            .settings
            .insert("host_switch".into(), SettingValue::Choice(1));

        // 現在値が 0 でも host_switch の変更は出さない。
        let mut cur_zero = st.clone();
        cur_zero
            .settings
            .insert("host_switch".into(), SettingValue::Choice(0));
        let changes_zero = diff_changes(&caps, &cur_zero, &target);
        assert!(
            !changes_zero
                .iter()
                .any(|c| matches!(c, Change::Setting { id, .. } if id == "host_switch"))
        );

        // 現在値が未設定 (absent) でも host_switch の変更は出さない。
        let mut cur_absent = st;
        cur_absent.settings.remove("host_switch");
        let changes_absent = diff_changes(&caps, &cur_absent, &target);
        assert!(
            !changes_absent
                .iter()
                .any(|c| matches!(c, Change::Setting { id, .. } if id == "host_switch"))
        );
    }
}
