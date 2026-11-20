//! デバイスの「前回の状態」の保存と復元 (起動時自動適用用)。
//!
//! 保存先: `%APPDATA%\DeviceHub\last-state\<model>.json` (中身は `DeviceState`)。
//! プリセットとは別枠で、機種ごとに 1 件だけを保持する。
//!
//! 保存はマージしながら行う: 読み込みは機器の状態次第で一部欠けることが
//! ある (無線機器のスリープ中など) ため、新しい状態に無い設定を古い保存
//! から落とさない。欠けた読みで良い状態を上書きしてしまうのを防ぐ。

use devhub_core::DeviceState;
use std::path::PathBuf;

fn path(model: &str) -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    let safe: String = model
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    Some(base.join("DeviceHub").join("last-state").join(format!("{safe}.json")))
}

pub fn load(model: &str) -> Option<DeviceState> {
    let p = path(model)?;
    let s = std::fs::read_to_string(p).ok()?;
    serde_json::from_str(&s).ok()
}

/// 前回の保存とマージして保存する (読みが欠けても設定を落とさない)。
pub fn save(model: &str, st: &DeviceState) {
    let Some(p) = path(model) else { return };
    let merged = match load(model) {
        Some(old) => merge_state(&old, st),
        None => st.clone(),
    };
    if let Some(d) = p.parent() {
        if std::fs::create_dir_all(d).is_err() {
            return;
        }
    }
    if let Ok(s) = serde_json::to_string_pretty(&merged) {
        let _ = crate::atomic::write(&p, &s);
    }
}

/// 状態のマージ: 新しい状態にある項目は新しい値を使い、新しい状態に
/// 無い項目は古い状態から引き継ぐ。プロファイル (現在の構成) は常に
/// 新しい状態のものを使う。
pub fn merge_state(old: &DeviceState, new: &DeviceState) -> DeviceState {
    let mut out = new.clone();
    for (k, v) in &old.settings {
        out.settings.entry(k.clone()).or_insert_with(|| v.clone());
    }
    if out.mouse.is_none() {
        out.mouse = old.mouse.clone();
    }
    if out.keyboard.is_none() {
        out.keyboard = old.keyboard.clone();
    }
    for (k, v) in &old.lighting {
        out.lighting.entry(*k).or_insert_with(|| v.clone());
    }
    if out.peq.is_none() {
        out.peq = old.peq.clone();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use devhub_core::{ProfileState, SettingValue};

    fn state(pairs: &[(&str, i64)]) -> DeviceState {
        DeviceState {
            profile: ProfileState {
                active: 0,
                names: vec![],
            },
            settings: pairs
                .iter()
                .map(|(k, v)| (k.to_string(), SettingValue::Choice(*v)))
                .collect(),
            mouse: None,
            keyboard: None,
            lighting: Default::default(),
            peq: None,
        }
    }

    #[test]
    fn merge_keeps_settings_missing_from_new_read() {
        let old = state(&[("a", 1), ("b", 2)]);
        let new = state(&[("b", 3), ("c", 4)]);
        let m = merge_state(&old, &new);
        // 新しい読みにある項目は新しい値、無い項目は古い値が残る。
        assert_eq!(m.settings["a"], SettingValue::Choice(1));
        assert_eq!(m.settings["b"], SettingValue::Choice(3));
        assert_eq!(m.settings["c"], SettingValue::Choice(4));
    }

    #[test]
    fn merge_without_old_is_identity() {
        let new = state(&[("a", 1)]);
        let m = merge_state(&state(&[]), &new);
        assert_eq!(m.settings.len(), 1);
        assert_eq!(m.settings["a"], SettingValue::Choice(1));
    }
}
