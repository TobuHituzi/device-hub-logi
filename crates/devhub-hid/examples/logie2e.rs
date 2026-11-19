//! Logitech HID++ ドライバ経路 (RealHub→driver→read/apply) の実機 E2E。
//!
//! scan でレシーバー配下のデバイスが列挙されること、info/caps/read/battery が
//! 取れることを確認する。書き込み系は、Fn 切替は反対値に変えて読み直してから
//! 元に戻して読み直す往復で、ポインタ速度は現在値をそのまま書き戻して
//! 読み直す (状態を変えない) 方法で検証する。使い方は引数なしで実行するだけ。

use devhub_core::backend::DeviceDriver;
use devhub_core::model::*;
use std::time::Duration;

fn main() {
    let hub = devhub_hid::connect().unwrap();
    // 1 回目の scan はプローブを裏で走らせるだけ。対応デバイスの数が
    // 安定するまで (最大 40 秒) 取り直す。寝ている機器は後から起きてくる。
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
    println!("-- scan result --");
    for d in &devs {
        println!(
            "  {} | {} | driver={:?} supported={} id={}",
            d.name, d.model, d.driver, d.supported, d.id.0
        );
    }
    let targets: Vec<&DeviceInfo> = devs
        .iter()
        .filter(|d| d.driver == DriverKind::Hidpp && d.supported)
        .collect();
    if targets.is_empty() {
        println!("NO HID++ DEVICES FOUND (devices asleep?)");
        return;
    }
    let mut fails = 0;
    macro_rules! check {
        ($name:expr, $cond:expr) => {
            if $cond {
                println!("  [OK] {}", $name);
            } else {
                fails += 1;
                println!("  [FAIL] {}", $name);
            }
        };
    }
    for info in targets {
        println!("== {} ==", info.name);
        let drv = match hub.driver(&info.id) {
            Ok(d) => d,
            Err(e) => {
                println!("  driver() failed: {e}");
                fails += 1;
                continue;
            }
        };
        let i = drv.info();
        println!(
            "  info: name={} kind={:?} fw={:?} battery={:?} asleep={}",
            i.name, i.kind, i.firmware, i.battery, i.asleep
        );
        check!("info name is real", !i.name.is_empty() && !i.name.contains("レシーバー"));
        let caps = drv.caps();
        println!(
            "  caps: battery={} settings={:?}",
            caps.battery,
            caps.settings.iter().map(|s| s.id.clone()).collect::<Vec<_>>()
        );
        let st = drv.read().unwrap();
        println!("  read: {:?}", st.settings);
        if let Ok(b) = drv.battery() {
            println!("  battery: {:?}", b);
            check!("battery percent present", b.percent.is_some());
        }
        // Fn 切替の往復 (反対値 → 読み直し → 元に戻す → 読み直し)。
        if let Some(v) = st.settings.get("fn_swap") {
            let orig = v.as_bool();
            println!("  fn_swap round-trip: start={orig}");
            let apply = |b: bool| {
                drv.apply(&Change::Setting {
                    id: "fn_swap".into(),
                    value: SettingValue::Bool(b),
                })
            };
            let read_fn = |drv: &std::sync::Arc<dyn DeviceDriver>| {
                drv.read().ok().and_then(|s| s.settings.get("fn_swap").map(|v| v.as_bool()))
            };
            check!("fn apply opposite", apply(!orig).is_ok());
            check!("fn read flipped", read_fn(&drv) == Some(!orig));
            check!("fn apply restore", apply(orig).is_ok());
            check!("fn read restored", read_fn(&drv) == Some(orig));
        }
        // ボタン割り当ての往復 (MX Ergo の戻るボタン: Forward に変えて
        // 読み直し、元に戻して読み直す)。
        if let Some(v) = st.settings.get("reprog_0053") {
            let orig = v.as_choice();
            println!("  reprog_0053 round-trip: start tid={orig:#06x}");
            let apply_tid = |t: i64| {
                drv.apply(&Change::Setting {
                    id: "reprog_0053".into(),
                    value: SettingValue::Choice(t),
                })
            };
            let read_tid = |drv: &std::sync::Arc<dyn DeviceDriver>| {
                drv.read()
                    .ok()
                    .and_then(|s| s.settings.get("reprog_0053").map(|v| v.as_choice()))
            };
            check!("reprog apply Forward", apply_tid(0x0056).is_ok());
            check!("reprog read Forward", read_tid(&drv) == Some(0x0056));
            check!("reprog apply restore", apply_tid(orig).is_ok());
            check!("reprog read restored", read_tid(&drv) == Some(orig));
        }
        // ポインタ速度は現在値を書き戻す (状態を変えずに書き込み経路だけ確認)。
        if let Some(v) = st.settings.get("pointer_speed") {
            let cur = v.as_num();
            println!("  pointer_speed write-back: {cur}");
            let r = drv.apply(&Change::Setting {
                id: "pointer_speed".into(),
                value: SettingValue::Num(cur),
            });
            check!("pointer apply same value", r.is_ok());
            let after = drv
                .read()
                .ok()
                .and_then(|s| s.settings.get("pointer_speed").map(|v| v.as_num()));
            check!("pointer read unchanged", after == Some(cur));
        }
    }
    println!("-- {} --", if fails == 0 { "ALL OK" } else { "FAILURES PRESENT" });
}
