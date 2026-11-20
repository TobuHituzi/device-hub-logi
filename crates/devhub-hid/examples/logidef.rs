//! 「既定」 (tid=0) の意味を実機で確かめるプローブ (ドライバ経路)。
//!
//! MX Ergo の戻るボタン (reprog_0053) に対して順に:
//!   1. 現在値を読む
//!   2. Forward (0x0056) へ変更 → 読み直し (既知の成功ケース)
//!   3. 0 (アプリの「既定」) へ変更 → 読み直し (効いていない疑い)
//!   4. 自分自身の CID (0x0053) へ変更 → 読み直し (既定相当の候補)
//!   5. 元の値へ復元 → 読み直し
//! 各ステップでデバイスが実際に報告する tid を出す。

use devhub_core::backend::DeviceDriver;
use devhub_core::model::*;
use std::time::Duration;

fn main() {
    let hub = devhub_hid::connect().unwrap();
    let _ = hub.scan().unwrap();
    let mut devs = Vec::new();
    let mut last_count = 0usize;
    let mut stable = 0;
    for _ in 0..10 {
        std::thread::sleep(Duration::from_secs(4));
        devs = hub.scan().unwrap();
        let n = devs
            .iter()
            .filter(|d| d.driver == DriverKind::Hidpp && d.supported)
            .count();
        if n > 0 && n == last_count {
            stable += 1;
            if stable >= 2 {
                break;
            }
        } else {
            stable = 0;
        }
        last_count = n;
    }
    let targets: Vec<&DeviceInfo> = devs
        .iter()
        .filter(|d| d.driver == DriverKind::Hidpp && d.supported)
        .collect();
    if targets.is_empty() {
        println!("NO HID++ DEVICES FOUND (devices asleep?)");
        return;
    }
    const ID: &str = "reprog_0053";
    for info in targets {
        let drv = match hub.driver(&info.id) {
            Ok(d) => d,
            Err(e) => {
                println!("== {} == driver() failed: {e}", info.name);
                continue;
            }
        };
        let read_tid = |drv: &std::sync::Arc<dyn DeviceDriver>| {
            drv.read()
                .ok()
                .and_then(|s| s.settings.get(ID).map(|v| v.as_choice()))
        };
        let Some(orig) = read_tid(&drv) else {
            println!("== {} == no {ID}, skipped", info.name);
            continue;
        };
        println!("== {} == default-semantics probe on {ID}", info.name);
        println!("  start tid = {orig:#06x}");
        let apply = |t: i64| {
            drv.apply(&Change::Setting {
                id: ID.into(),
                value: SettingValue::Choice(t),
            })
        };
        for (label, t) in [
            ("Forward 0x0056", 0x0056i64),
            ("zero 0x0000 (app default)", 0x0000),
            ("own CID 0x0053", 0x0053),
        ] {
            match apply(t) {
                Ok(()) => println!("  apply {label}: OK, device reports {:?}", read_tid(&drv)),
                Err(e) => println!("  apply {label}: ERROR: {e}"),
            }
        }
        match apply(orig) {
            Ok(()) => println!("  restore {orig:#06x}: OK, device reports {:?}", read_tid(&drv)),
            Err(e) => println!("  restore {orig:#06x}: ERROR: {e}"),
        }
    }
    println!("-- probe done --");
}
