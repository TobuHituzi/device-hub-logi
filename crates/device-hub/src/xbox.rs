//! Xbox コントローラーの電池残量 (Windows.Gaming.Input、クリーンルーム実装)。
//!
//! Windows.Gaming.Input の `RawGameController` は USB・Bluetooth・Xbox ワイヤレス
//! アダプターのどれで接続されたコントローラーも列挙する。`TryGetBatteryReport()` が
//! 返す `Windows.Devices.Power.BatteryReport` の残量 (mWh) と満充電容量 (mWh) から
//! パーセントを計算する。有線で電池レポートが無いものや、コントローラーが 1 台も
//! 無いときは単に空の一覧を返す (エラーにしない)。
//!
//! 取得は 60 秒ごとの専用スレッドで行い、UI スレッドを止めない。

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender};
use std::time::Duration;

/// 電池残量の更新間隔 (秒)。
pub const POLL_EVERY: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XboxBattery {
    /// 接続ごとに変わる識別子 (NonRoamableId)。一覧の入れ替えに使う。
    pub id: String,
    /// 表示名 (DisplayName。取れなければ "Xbox コントローラー N")。
    pub name: String,
    /// 残量 (0..=100)。電池レポートが取れなければ None。
    pub percent: Option<u8>,
    /// 充電中か。
    pub charging: bool,
    /// 接続方式の表示 ("USB" / "ワイヤレス")。
    pub connection: String,
}

/// 電池残量のポーリングを始める。最初の結果はすぐに届き、以後 60 秒ごとに届く。
/// 受け取り側 (Receiver) を落とすとスレッドは終了する。
pub fn start() -> Option<UnboundedReceiver<Vec<XboxBattery>>> {
    let (tx, rx) = futures::channel::mpsc::unbounded();
    std::thread::Builder::new()
        .name("devhub-xbox".into())
        .spawn(move || poll_loop(tx))
        .ok()?;
    Some(rx)
}

fn poll_loop(tx: UnboundedSender<Vec<XboxBattery>>) {
    #[cfg(windows)]
    {
        use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};
        // WinRT の呼び出しにはスレッドの COM 初期化が要る。既に初期化済みの
        // 場合は失敗するが、そのまま WinRT を使えるので無視する。
        let initialized = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok();
        loop {
            if tx.unbounded_send(poll_batteries()).is_err() {
                break;
            }
            std::thread::sleep(POLL_EVERY);
        }
        if initialized {
            unsafe { RoUninitialize() };
        }
    }
    #[cfg(not(windows))]
    {
        let _ = tx.unbounded_send(Vec::new());
    }
}

#[cfg(windows)]
fn poll_batteries() -> Vec<XboxBattery> {
    use windows::Gaming::Input::RawGameController;
    use windows::System::Power::BatteryStatus;

    let Ok(controllers) = RawGameController::RawGameControllers() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (i, pad) in controllers.into_iter().enumerate() {
        let report = match pad.TryGetBatteryReport() {
            Ok(r) => r,
            // 有線接続など電池レポートを持たないコントローラーは対象外。
            Err(_) => continue,
        };
        let charging = report
            .Status()
            .map(|s| s == BatteryStatus::Charging)
            .unwrap_or(false)
            || report
                .ChargeRateInMilliwatts()
                .ok()
                .and_then(|r| r.Value().ok())
                .is_some_and(|rate| rate > 0);
        let remaining = report
            .RemainingCapacityInMilliwattHours()
            .ok()
            .and_then(|r| r.Value().ok());
        let full = report
            .FullChargeCapacityInMilliwattHours()
            .ok()
            .and_then(|r| r.Value().ok());
        let percent = match (remaining, full) {
            (Some(rem), Some(full)) if rem >= 0 && full > 0 => {
                Some(((rem as i64 * 100 / full as i64).clamp(0, 100)) as u8)
            }
            _ => None,
        };
        // 残量も充電状態も分からないコントローラーは表示しない。
        if percent.is_none() && !charging {
            continue;
        }
        let name = pad
            .DisplayName()
            .map(|h| h.to_string_lossy())
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("Xbox コントローラー {}", i + 1));
        let id = pad
            .NonRoamableId()
            .map(|h| h.to_string_lossy())
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("xbox-{i}"));
        let connection = if pad.IsWireless().unwrap_or(false) {
            "ワイヤレス"
        } else {
            "USB"
        };
        out.push(XboxBattery {
            id,
            name,
            percent,
            charging,
            connection: connection.to_string(),
        });
    }
    out
}
