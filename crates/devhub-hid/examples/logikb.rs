//! キーボード側 HID++ の reprog 書き込み往復プローブ (ドライバ経路)。
//!
//! アプリでマウスの割り当て変更はできたがキーボード (K860) ができなかった
//! 件の切り分け用。fn_swap を持つデバイスをキーボードとみなし、先頭 3 つの
//! reprog_* 設定について「別の割り当てへ変更 → 読み直し → 元へ復元 →
//! 読み直し」を実行し、失敗時はドライバのエラー文をそのまま出す。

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
    for info in targets {
        let drv = match hub.driver(&info.id) {
            Ok(d) => d,
            Err(e) => {
                println!("== {} == driver() failed: {e}", info.name);
                continue;
            }
        };
        let st = match drv.read() {
            Ok(s) => s,
            Err(e) => {
                println!("== {} == read() failed: {e}", info.name);
                continue;
            }
        };
        if !st.settings.contains_key("fn_swap") {
            println!("== {} == not the keyboard (no fn_swap), skipped", info.name);
            continue;
        }
        println!("== {} == KEYBOARD reprog write probe", info.name);
        let caps = drv.caps();
        let mut reprog_ids: Vec<String> = st
            .settings
            .keys()
            .filter(|k| k.starts_with("reprog_"))
            .cloned()
            .collect();
        reprog_ids.sort();
        println!("  reprog settings present: {}", reprog_ids.len());
        let mut tried = 0;
        for id in &reprog_ids {
            if tried >= 3 {
                break;
            }
            let orig = st.settings.get(id).map(|v| v.as_choice()).unwrap_or(-1);
            // 変更先は caps の選択肢から「現在値と違い、0 (既定) でない」最初のもの。
            let target = caps
                .settings
                .iter()
                .find(|s| &s.id == id)
                .and_then(|s| match &s.kind {
                    SettingKind::Choice { options } => options
                        .iter()
                        .map(|o| o.value)
                        .find(|v| *v != orig && *v != 0),
                    _ => None,
                });
            let Some(target) = target else {
                println!("  {id}: no alternative target, skipped");
                continue;
            };
            tried += 1;
            println!("  {id}: orig tid={orig:#06x} -> try tid={target:#06x}");
            let apply = |t: i64| {
                drv.apply(&Change::Setting {
                    id: id.clone(),
                    value: SettingValue::Choice(t),
                })
            };
            let read_back = |drv: &std::sync::Arc<dyn DeviceDriver>| {
                drv.read()
                    .ok()
                    .and_then(|s| s.settings.get(id).map(|v| v.as_choice()))
            };
            match apply(target) {
                Ok(()) => println!("    apply target: OK, read back = {:?}", read_back(&drv)),
                Err(e) => println!("    apply target: ERROR: {e}"),
            }
            match apply(orig) {
                Ok(()) => println!("    restore: OK, read back = {:?}", read_back(&drv)),
                Err(e) => println!("    restore: ERROR: {e}"),
            }
        }
        if tried == 0 {
            println!("  no reprog target tried");
        }
    }
    println!("-- probe done --");
}
