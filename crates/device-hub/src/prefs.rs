//! アプリの設定 (`%APPDATA%\DeviceHub\prefs.json`)。デバイスの設定はデバイス側にあるので、
//! ここに置くのは見た目と UI の状態だけ。

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    /// "dark" | "light"
    pub theme: String,
    pub accent: u8,
    /// フォント (theme::FONT_OPTIONS の id)。
    pub font: String,
    /// GPU ガラス (false で不透明な面)。
    pub glass: bool,
    /// アニメーション。
    pub motion: bool,
    /// 壁紙画像のパス (None = オーロラ)。
    pub wallpaper: Option<String>,
    /// 最後に開いたデバイス。
    pub last_device: Option<String>,
    /// 背面に回ったら描画を止める (ゲーム中に裏で開いていても負荷ゼロ)。
    pub idle_throttle: bool,
    /// 起動時にファームウェア更新を確認する (24 時間に 1 回まで)。
    pub fw_check: bool,
    /// 更新が見つかったら Windows 通知にも出す (既定 OFF)。
    pub fw_native_notify: bool,
    /// Windows 起動時に自動起動する (HKCU の Run キー登録)。
    #[serde(default)]
    pub autostart: bool,
    /// 起動時はウィンドウを出さずタスクトレイに格納する。
    #[serde(default)]
    pub start_in_tray: bool,
    /// 最小化したときにタスクトレイへ格納する (タスクバーに出さない)。
    #[serde(default)]
    pub minimize_to_tray: bool,
    /// 閉じるボタンで終了せずタスクトレイへ格納する。
    #[serde(default)]
    pub close_to_tray: bool,
    /// 起動時にデバイスの前回の状態を復元する (既定は ON)。
    #[serde(default = "default_true")]
    pub restore_last_state: bool,
    /// 旧: マウスの Easy-Switch 切替にキーボードを連動させる (v0.4.5 まで既定 OFF)。
    /// v0.4.6 から既定 ON にしたため、実効値は `host_follow_on()` を使う
    /// (この旧フィールドは移行用に残すだけ)。
    #[serde(default)]
    pub host_follow: bool,
    /// Easy-Switch 連動の明示設定。None = 未設定 (既定 ON)。
    /// 既存 prefs.json の旧 `host_follow: false` は「既定のまま」か
    /// 「意図して OFF」か区別できないため、未設定なら ON として扱い、
    /// トグルを触った時点でここへ明示値を書く。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_follow_v2: Option<bool>,
    /// タスクトレイに電池残量を表示する (既定は ON)。
    #[serde(default = "default_true")]
    pub battery_tray: bool,
    /// デバイスごとの残量アイコンを表示するマスタートグル (既定は ON)。
    #[serde(default = "default_true")]
    pub battery_icons: bool,
    /// 残量アイコンを非表示にするデバイスキーのリスト。
    #[serde(default)]
    pub battery_icon_hidden: Vec<String>,
    /// 電池残量の表示方式: "strip" (タスクバーストリップ、既定) |
    /// "icons" (個別トレイアイコン) | "none"。
    #[serde(default = "default_battery_display")]
    pub battery_display: String,
    /// ストリップでデバイスごとにピル (カプセル) 背景を付ける。
    #[serde(default)]
    pub battery_strip_pill: bool,
    /// 起動時にアプリ本体の更新を確認する (既定は ON)。
    #[serde(default = "default_true")]
    pub auto_update_check: bool,
    /// デバイスの別名 (DeviceId → 表示名)。
    pub nicknames: std::collections::BTreeMap<String, String>,
    /// ユーザーが保存した EQ プリセット (USB DAC 共通)。
    pub eq_presets: Vec<EqPreset>,
    /// ライブライティング (DirectDrive) の設定。
    pub livefx: crate::livefx::FxPrefs,
    /// 保存した設定プロファイル (デバイスごとの Change 列)。
    #[serde(default)]
    pub profiles: Vec<SavedProfile>,
    /// アプリ連動ルール (そのアプリが前面の間、デバイスごとのプリセットを適用)。
    #[serde(default)]
    pub app_rules: Vec<AppRule>,
    /// どのアプリにも一致しないときに適用するデフォルト (デバイスごとのプリセット)。
    /// app_rules が空のときは適用しない (自動化そのものが無効)。
    #[serde(default)]
    pub default_presets: Vec<PresetRef>,
    /// 旧: デフォルトプロファイル名 (v0.4.5 まで)。default_presets が空の間だけ
    /// 旧形式として適用し、デフォルトを選び直したら消す。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub default_profile: String,
    /// 旧形式のプロセス監視ルール。読み込み時に app_rules へ移行して消す
    /// (移行用に残してあるだけ — 新規に書かない)。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proc_rules: Vec<ProcRule>,
    /// USB 実測 (USBPcap) の手入力対象: ハブ番号・IN EP 番号・Report ID (-1=全件)。
    /// USB アドレスは接続ごとに変わるので保存しない。
    #[serde(default = "default_usb_hub")]
    pub usb_hub: u16,
    #[serde(default = "default_usb_ep")]
    pub usb_ep: u8,
    #[serde(default = "default_usb_report")]
    pub usb_report: i16,
    /// USB 対象の製品選択: PnP インスタンス ID (`USB\VID_xxxx&PID_yyyy\<serial>`)。
    /// 再接続・ポート変更でアドレスが変わってもこれで再解決する。
    #[serde(default)]
    pub usb_pick: String,
}

fn default_true() -> bool {
    true
}

fn default_battery_display() -> String {
    "strip".into()
}

fn default_usb_hub() -> u16 {
    1
}
fn default_usb_ep() -> u8 {
    1
}
fn default_usb_report() -> i16 {
    -1
}

/// 設定プロファイル — 録画した `Change` を順に再生して適用する。
/// 対象デバイスは複数選べ、デバイスごとに変更列を持つ。
#[derive(Clone, Debug, Serialize)]
pub struct SavedProfile {
    pub name: String,
    /// 対象デバイスごとの変更列。
    #[serde(default)]
    pub devices: Vec<ProfileTarget>,
}

/// プロファイル内の 1 デバイスぶん。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProfileTarget {
    /// 対象デバイス (DeviceId.0)。
    pub device: String,
    /// 録画/手動で集めた変更 (適用はこの順)。
    #[serde(default)]
    pub changes: Vec<devhub_core::Change>,
}

// 旧形式 (単一 `device` + `changes`) のファイルも読めるよう手動で復元する。
impl<'de> Deserialize<'de> for SavedProfile {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Repr {
            name: String,
            #[serde(default)]
            devices: Vec<ProfileTarget>,
            // 旧形式フィールド。
            #[serde(default)]
            device: Option<String>,
            #[serde(default)]
            changes: Vec<devhub_core::Change>,
        }
        let r = Repr::deserialize(de)?;
        let mut devices = r.devices;
        if let Some(d) = r.device {
            if !devices.iter().any(|t| t.device == d) {
                devices.push(ProfileTarget {
                    device: d,
                    changes: r.changes,
                });
            }
        }
        Ok(SavedProfile {
            name: r.name,
            devices,
        })
    }
}

/// デバイスごとのプリセット参照 (自動化のデフォルト/ルールで選ぶもの)。
/// プリセット本体は `%APPDATA%\DeviceHub\presets\<model>\<preset>.json`。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetRef {
    /// 対象デバイス (DeviceId.0)。
    pub device: String,
    /// 機種識別子 (プリセットの保存フォルダ名)。
    pub model: String,
    /// プリセット名。
    pub preset: String,
}

/// アプリ連動ルール: exe 名がフォアグラウンドの間、デバイスごとに選んだ
/// プリセットを適用する。同じアプリに複数ルールがあれば並び順に全部適用
/// する (下が優先)。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppRule {
    /// 監視する exe 名 (小文字・部分一致。例: "valorant" / ".exe" なしでも可)。
    pub process: String,
    /// 前面の間に適用するプリセット (デバイスごとに 1 件まで)。
    #[serde(default)]
    pub presets: Vec<PresetRef>,
    /// 旧: 前面の間に適用するプロファイル名 (v0.4.5 まで)。
    /// presets が空の間だけ旧形式として適用し、ルールを編集したら消す。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub profile: String,
    /// 無効にすると評価しない (適用中に OFF ならデフォルトへ戻る)。
    #[serde(default = "proc_rule_enabled")]
    pub enabled: bool,
}

/// 旧形式のプロセス監視ルール (デバイス + on_fg/on_leave)。移行専用。
/// 新形式への変換は `Prefs::migrate` 参照。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProcRule {
    /// 監視する exe 名 (小文字・部分一致。例: "valorant" / ".exe" なしでも可)。
    pub process: String,
    /// 対象デバイス (DeviceId.0)。
    pub device: String,
    /// フォアグラウンドになったときに適用するプロファイル名。
    pub on_fg: String,
    /// フォアグラウンドを外れたときに適用するプロファイル名 (空 = 何もしない)。
    #[serde(default)]
    pub on_leave: String,
    /// 無効にすると評価しない (適用中に OFF なら on_leave が走る)。
    #[serde(default = "proc_rule_enabled")]
    pub enabled: bool,
}

fn proc_rule_enabled() -> bool {
    true
}

/// 保存した EQ プリセット。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EqPreset {
    pub name: String,
    /// プリアンプ (EQ ボリューム) dB。None なら触らない。
    #[serde(default)]
    pub preamp: Option<f32>,
    pub bands: Vec<devhub_core::model::PeqBand>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            theme: "dark".into(),
            accent: 0,
            font: "modern".into(),
            glass: true,
            motion: true,
            wallpaper: None,
            last_device: None,
            idle_throttle: true,
            fw_check: true,
            fw_native_notify: false,
            autostart: false,
            start_in_tray: false,
            minimize_to_tray: false,
            close_to_tray: false,
            restore_last_state: true,
            host_follow: false,
            host_follow_v2: None,
            battery_tray: true,
            battery_icons: true,
            battery_icon_hidden: vec![],
            battery_display: default_battery_display(),
            battery_strip_pill: false,
            auto_update_check: true,
            nicknames: Default::default(),
            eq_presets: vec![],
            livefx: Default::default(),
            profiles: vec![],
            app_rules: vec![],
            default_presets: vec![],
            default_profile: String::new(),
            proc_rules: vec![],
            usb_hub: default_usb_hub(),
            usb_ep: default_usb_ep(),
            usb_report: default_usb_report(),
            usb_pick: String::new(),
        }
    }
}

fn path() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("DeviceHub").join("prefs.json"))
}

impl Prefs {
    pub fn load() -> Self {
        let mut prefs: Self = path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        prefs.migrate();
        prefs
    }

    /// 旧形式 (proc_rules: デバイス + on_fg/on_leave) を新形式
    /// (app_rules + default_profile) へ移行する (純粋関数 — テスト可能)。
    ///
    /// - 各旧ルール → AppRule { process, profile: on_fg, enabled }。
    ///   (process, profile) で重複排除し、enabled はどれか有効なら有効。
    ///   同じアプリでデバイス/プロファイルが違う旧ルールは複数ルールとして残る
    ///   (並び順に全部適用される)。
    /// - default_profile が空なら、旧ルールの on_leave で最も多いものを採用
    ///   (同数なら最初に出たもの)。
    /// - 移行後は proc_rules を消す (次回保存でファイルからも消える)。
    ///   app_rules が既にある場合は新形式が正なので変換せず旧形式だけ捨てる。
    pub fn migrate(&mut self) {
        if self.proc_rules.is_empty() {
            return;
        }
        let old = std::mem::take(&mut self.proc_rules);
        if !self.app_rules.is_empty() {
            return;
        }
        for r in &old {
            let process = r.process.trim().to_string();
            if process.is_empty() || r.on_fg.is_empty() {
                continue;
            }
            if let Some(a) = self
                .app_rules
                .iter_mut()
                .find(|a| a.process == process && a.profile == r.on_fg)
            {
                a.enabled = a.enabled || r.enabled;
            } else {
                self.app_rules.push(AppRule {
                    process,
                    presets: vec![],
                    profile: r.on_fg.clone(),
                    enabled: r.enabled,
                });
            }
        }
        if self.default_profile.is_empty() {
            // 最頻の on_leave (同数なら最初に出たもの)。
            let mut counts: Vec<(&str, usize)> = vec![];
            for r in &old {
                if r.on_leave.is_empty() {
                    continue;
                }
                if let Some(c) = counts.iter_mut().find(|(n, _)| *n == r.on_leave) {
                    c.1 += 1;
                } else {
                    counts.push((&r.on_leave, 1));
                }
            }
            // 同数なら最初に出たものを選ぶ (counts は出現順)。
            if let Some(best) = counts.iter().map(|(_, c)| *c).max() {
                if let Some((name, _)) = counts.iter().find(|(_, c)| *c == best) {
                    self.default_profile = (*name).to_string();
                }
            }
        }
    }

    /// Easy-Switch 連動の実効値 (未設定なら既定 ON)。
    pub fn host_follow_on(&self) -> bool {
        self.host_follow_v2.unwrap_or(true)
    }

    pub fn save(&self) {
        let Some(p) = path() else { return };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = crate::atomic::write(&p, &s);
        }
    }

    pub fn light(&self) -> bool {
        self.theme == "light"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn old(process: &str, device: &str, on_fg: &str, on_leave: &str, enabled: bool) -> ProcRule {
        ProcRule {
            process: process.into(),
            device: device.into(),
            on_fg: on_fg.into(),
            on_leave: on_leave.into(),
            enabled,
        }
    }

    #[test]
    fn migrate_old_rules_to_app_rules() {
        let mut p = Prefs::default();
        p.proc_rules = vec![
            old("valorant", "mouse", "fps", "desk", true),
            // 同じアプリ・別デバイス・別プロファイル → 別ルールとして残る。
            old("valorant", "kbd", "fps-kbd", "desk", true),
            // (process, profile) 重複 → 1 件に集約、enabled は OR。
            old("valorant", "mouse2", "fps", "other", false),
            old("chrome", "mouse", "browse", "desk", false),
        ];
        p.migrate();
        assert!(p.proc_rules.is_empty());
        assert_eq!(p.app_rules.len(), 3);
        assert_eq!(p.app_rules[0].process, "valorant");
        assert_eq!(p.app_rules[0].profile, "fps");
        assert!(p.app_rules[0].enabled);
        assert_eq!(p.app_rules[1].profile, "fps-kbd");
        assert_eq!(p.app_rules[2].process, "chrome");
        assert!(!p.app_rules[2].enabled);
        // on_leave 最頻は desk (3 回)。
        assert_eq!(p.default_profile, "desk");
    }

    #[test]
    fn migrate_default_tie_picks_first() {
        let mut p = Prefs::default();
        p.proc_rules = vec![
            old("a", "m", "pa", "first", true),
            old("b", "m", "pb", "second", true),
            old("c", "m", "pc", "second", true),
            old("d", "m", "pd", "first", true),
        ];
        p.migrate();
        assert_eq!(p.default_profile, "first");
    }

    #[test]
    fn migrate_keeps_existing_default_and_app_rules() {
        // 新形式が既にあれば変換しない (旧形式は捨てるだけ)。
        let mut p = Prefs::default();
        p.app_rules.push(AppRule {
            process: "game".into(),
            presets: vec![],
            profile: "fps".into(),
            enabled: true,
        });
        p.default_profile = "desk".into();
        p.proc_rules = vec![old("valorant", "mouse", "fps", "other", true)];
        p.migrate();
        assert_eq!(p.app_rules.len(), 1);
        assert_eq!(p.default_profile, "desk");
        assert!(p.proc_rules.is_empty());
    }

    #[test]
    fn migrate_empty_on_leave_no_default() {
        let mut p = Prefs::default();
        p.proc_rules = vec![old("valorant", "mouse", "fps", "", true)];
        p.migrate();
        assert_eq!(p.app_rules.len(), 1);
        assert_eq!(p.default_profile, "");
    }

    #[test]
    fn old_prefs_json_migrates_on_parse() {
        // 旧 prefs.json の形 (proc_rules のみ) を読んで移行できること。
        let mut q: Prefs = serde_json::from_str(
            r#"{"proc_rules":[{"process":"valorant","device":"mouse","on_fg":"fps","on_leave":"desk"}]}"#,
        )
        .unwrap();
        q.migrate();
        assert_eq!(q.app_rules.len(), 1);
        assert_eq!(q.app_rules[0].profile, "fps");
        assert!(q.app_rules[0].enabled);
        assert_eq!(q.default_profile, "desk");
        // 保存し直すと旧フィールドは出ない。
        let s = serde_json::to_string(&q).unwrap();
        assert!(!s.contains("proc_rules"), "{s}");
        assert!(s.contains("app_rules"), "{s}");
    }

    #[test]
    fn preset_refs_roundtrip_and_legacy_profile_kept() {
        // v0.4.6 形式 (デバイスごとのプリセット) が往復し、旧プロファイル参照も読める。
        let q: Prefs = serde_json::from_str(
            r#"{"app_rules":[{"process":"game","presets":[{"device":"m1","model":"mx-ergo","preset":"fps"}],"enabled":true},{"process":"old","profile":"desk"}],"default_presets":[{"device":"m1","model":"mx-ergo","preset":"normal"}]}"#,
        )
        .unwrap();
        assert_eq!(q.app_rules[0].presets.len(), 1);
        assert_eq!(q.app_rules[0].presets[0].preset, "fps");
        assert_eq!(q.app_rules[1].profile, "desk");
        assert_eq!(q.default_presets[0].model, "mx-ergo");
        // 空の旧 profile は保存時に出ない。
        let s = serde_json::to_string(&q).unwrap();
        assert_eq!(s.matches("\"profile\"").count(), 1, "{s}");
    }

    #[test]
    fn host_follow_defaults_on_until_explicitly_set() {
        // 旧 prefs (host_follow: false のみ) でも未設定扱いで ON。
        let q: Prefs = serde_json::from_str(r#"{"host_follow":false}"#).unwrap();
        assert!(q.host_follow_on());
        let q: Prefs = serde_json::from_str(r#"{"host_follow_v2":false}"#).unwrap();
        assert!(!q.host_follow_on());
        assert!(Prefs::default().host_follow_on());
    }
}
