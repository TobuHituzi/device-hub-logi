//! アプリ連動 — フォアグラウンドの exe 名を見て、プロファイルを自動適用する。
//!
//! 管理モデルはアプリ中心: `prefs.app_rules` の「アプリ → プロファイル」と
//! `prefs.default_profile` (デフォルト) だけを持つ。~1 秒おきに前面 exe を評価し、
//! 「今あるべきプロファイル列」(一致したルールのプロファイル、無ければデフォルト)
//! が前回適用した列と変わったときだけ適用する。最小化中も 33ms ティッカー経由で動く。
//!
//! 評価ルール:
//! - 前面 exe が解決できない tick は遷移しない (権限の高い窓で誤って戻さない)。
//! - 前面が 2 tick 連続で同じときだけ評価 (高速 alt-tab の中間状態へ書かない)。
//! - 同じアプリに複数ルールが一致したら並び順に全部適用 (下のルールほど優先)。
//! - ルールが 1 件も無ければ自動化しない (デフォルトだけでは適用しない)。
//!   適用中にルールが全削除されたら、デフォルトがあれば一度だけ戻して管理を終える。
//! - 起動後の最初の安定評価で、あるべき列 (デフォルト含む) を適用する。
//!
//! デバイスが書き込みを受理できない (読み込み中・構成切替中・スリープ中) 時点の
//! 変更は `proc_pending` に積み、受理可能になってから drain する — 無言で消えない。

use crate::app::Shell;
use crate::prefs::AppRule;
use devhub_core::{Change, DeviceId};
use gpui_kit::prelude::*;

/// 前面ウィンドウの exe 名 (小文字・拡張子つき)。
#[cfg(windows)]
pub fn foreground_app() -> Option<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 520];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            h,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(h);
        if !ok || len == 0 {
            return None;
        }
        String::from_utf16_lossy(&buf[..len as usize])
            .rsplit(['\\', '/'])
            .next()
            .map(|s| s.to_lowercase())
    }
}

#[cfg(not(windows))]
pub fn foreground_app() -> Option<String> {
    None
}

/// 可視ウィンドウを持つプロセスの一覧 `(exe 名, 代表ウィンドウタイトル)`。
/// フォアグラウンドになり得るプロセスだけ = ルールが実際に発火し得るものだけ。
/// 先頭は現在フォアグラウンドのプロセス。
#[cfg(windows)]
pub fn running_apps() -> Vec<(String, String)> {
    use std::collections::BTreeMap;
    use windows::core::BOOL;
    use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM};
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
    };
    unsafe {
        // 可視窓の (pid, タイトル) を集める。
        struct Acc {
            v: Vec<(u32, String)>,
        }
        unsafe extern "system" fn cb(h: HWND, l: LPARAM) -> BOOL {
            let acc = &mut *(l.0 as *mut Acc);
            if IsWindowVisible(h).as_bool() {
                let mut t = [0u16; 256];
                let n = GetWindowTextW(h, &mut t) as usize;
                let mut pid = 0u32;
                GetWindowThreadProcessId(h, Some(&mut pid));
                if pid != 0 {
                    acc.v.push((
                        pid,
                        if n > 0 {
                            String::from_utf16_lossy(&t[..n])
                        } else {
                            String::new()
                        },
                    ));
                }
            }
            BOOL(1)
        }
        let mut acc = Acc { v: vec![] };
        let _ = EnumWindows(Some(cb), LPARAM(&mut acc as *mut _ as isize));
        // pid → exe 名を引き、exe でまとめる (代表タイトルは最初の非空のもの)。
        let mut map: BTreeMap<String, String> = BTreeMap::new();
        for (pid, title) in acc.v {
            let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                continue;
            };
            let mut buf = [0u16; 520];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(
                h,
                PROCESS_NAME_WIN32,
                windows::core::PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .is_ok();
            let _ = CloseHandle(h);
            if !ok || len == 0 {
                continue;
            }
            let exe = String::from_utf16_lossy(&buf[..len as usize])
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or_default()
                .to_lowercase();
            if exe.is_empty() {
                continue;
            }
            let e = map.entry(exe).or_default();
            if e.is_empty() && !title.is_empty() {
                *e = title;
            }
        }
        let fg = foreground_app().unwrap_or_default();
        let mut v: Vec<(String, String)> = map.into_iter().collect();
        v.sort_by(|a, b| (b.0 == fg).cmp(&(a.0 == fg)).then_with(|| a.0.cmp(&b.0)));
        v
    }
}

#[cfg(not(windows))]
pub fn running_apps() -> Vec<(String, String)> {
    vec![]
}

/// exe 名がルールの process に一致するか (小文字・部分一致)。
fn rule_matches(rule: &AppRule, fg: &str) -> bool {
    let pat = rule.process.trim().to_lowercase();
    !pat.is_empty() && fg.contains(&pat)
}

/// 今あるべきプロファイル列 (純粋関数 — 副作用なし)。
///
/// 有効で前面に一致するルールのプロファイルを並び順に集め、同名は先頭だけ残す。
/// 一致が無ければデフォルト (空でなければ 1 件)。ルールが 1 件も無ければ
/// 自動化そのものが無効なので空 (デフォルトだけでは適用しない)。
fn desired_profiles(rules: &[AppRule], default_profile: &str, fg: &str) -> Vec<String> {
    if rules.is_empty() {
        return vec![];
    }
    let mut out: Vec<String> = vec![];
    for r in rules {
        if r.enabled && !r.profile.is_empty() && rule_matches(r, fg) && !out.contains(&r.profile) {
            out.push(r.profile.clone());
        }
    }
    if out.is_empty() && !default_profile.is_empty() {
        out.push(default_profile.to_string());
    }
    out
}

impl Shell {
    /// デバイスが今書き込みを受理できるか (読み込み済み・切替中でない・起きている)。
    fn device_applyable(&self, id: &DeviceId) -> bool {
        let Some(s) = self.hub.session(id) else {
            return false;
        };
        if !s.ready() || s.switching_profile {
            return false;
        }
        // スリープ中の実機は書き込みが応答タイムアウトする (mf8 系) → 覚醒を待つ。
        !self.hub.devices.iter().any(|d| d.id == *id && d.asleep)
    }

    /// `changes` を先頭から受理できるだけ `hub.apply` で送り、残りを `proc_pending`
    /// に積む。戻り値は (送れた件数, 保留した件数)。
    ///
    /// `Change::Profile` (構成切替) を途中に含んでいても、切替が始まった時点で
    /// 以降を保留に回すので順序が守られる。
    pub fn apply_changes(&mut self, id: &DeviceId, changes: Vec<Change>) -> (usize, usize) {
        let n = changes.len();
        let mut i = 0;
        while i < n && self.device_applyable(id) {
            self.hub.apply(id, changes[i].clone());
            i += 1;
        }
        if i < n {
            // 同じデバイスの滞留があれば末尾のキューへ追記 (順序を保ち、
            // 未接続のまま遷移を繰り返してもエントリ数が増えない)。
            let rest = changes[i..].to_vec();
            if let Some((_, q)) = self.proc_pending.iter_mut().find(|(d, _)| *d == id.0) {
                q.extend(rest);
            } else {
                self.proc_pending.push((id.0.clone(), rest));
            }
        }
        (i, n - i)
    }

    /// 保留分を、受理可能になったデバイスへ流す (proc_tick から毎回呼ぶ)。
    fn proc_drain(&mut self, cx: &mut Context<Self>) {
        if self.proc_pending.is_empty() {
            return;
        }
        let mut pending = std::mem::take(&mut self.proc_pending);
        let mut progress = false;
        for (did, q) in pending.iter_mut() {
            let id = DeviceId(did.clone());
            // 未接続だったデバイスが後から挿された → セッションを開いて読み込み開始。
            if self.hub.session(&id).is_none()
                && self.hub.devices.iter().any(|d| d.id == id && d.supported)
            {
                self.hub.open(&id, false);
            }
            // 開き損ねたセッション (Failed) は 10 秒おきに開き直す。
            if let Some(s) = self.hub.session(&id) {
                if matches!(s.status, crate::store::Status::Failed(_)) {
                    let due = self
                        .proc_retry
                        .get(did)
                        .is_none_or(|t| t.elapsed() > std::time::Duration::from_secs(10));
                    if due {
                        self.proc_retry
                            .insert(did.clone(), std::time::Instant::now());
                        self.hub.reload(&id);
                    }
                }
            }
            let had = q.len();
            while !q.is_empty() && self.device_applyable(&id) {
                let c = q.remove(0);
                self.hub.apply(&id, c);
                progress = true;
            }
            if had > 0 && q.is_empty() {
                self.toast(
                    format!("予約していたプロファイル分を適用しました ({did})"),
                    false,
                    cx,
                );
            }
        }
        pending.retain(|(_, q)| !q.is_empty());
        self.proc_pending = pending;
        if progress {
            cx.notify();
        }
    }

    /// プロファイル名で適用 (バンドル全体を全対象デバイスへ流す)。
    /// 戻り値は (送れた件数, 保留した件数, 全件数)。見つからなければ None。
    fn apply_profile_named(&mut self, name: &str) -> Option<(usize, usize, usize)> {
        let profile = self
            .prefs
            .profiles
            .iter()
            .find(|p| p.name == name)
            .cloned()?;
        let (mut sent, mut held, mut n) = (0usize, 0usize, 0usize);
        for t in &profile.devices {
            let id = DeviceId(t.device.clone());
            // セッションを開けるなら開く。未接続/未 ready でも諦めず、変更は
            // apply_changes が保留キューへ積む (接続・覚醒・読み込み後に drain)。
            if self.hub.session(&id).is_none()
                && self.hub.devices.iter().any(|d| d.id == id && d.supported)
            {
                self.hub.open(&id, false);
            }
            n += t.changes.len();
            let (s, h) = self.apply_changes(&id, t.changes.clone());
            sent += s;
            held += h;
        }
        Some((sent, held, n))
    }

    /// ~1 秒おきに呼ぶ。フォアグラウンド遷移でプロファイルを適用する。
    ///
    /// - 前面 exe の解決に失敗した tick は遷移評価しない (権限の高い窓などで
    ///   None になると全ルールが「離脱」と誤判定されてデフォルトを書き込むのを防ぐ)。
    /// - 前面が 2 tick 連続で同じときだけ評価する (alt-tab を速く往復した
    ///   中間状態へ EEPROM 書き込みをしない = フラッシュ保護)。
    /// - あるべきプロファイル列が前回適用分と変わったときだけ、その列を順に適用する
    ///   (アプリ A → アプリ B の直接切替でも B の列がそのまま勝つ)。
    pub fn proc_tick(&mut self, cx: &mut Context<Self>) {
        self.proc_drain(cx);
        if self.prefs.app_rules.is_empty() {
            // ルール全削除 = 管理下から外れた。適用中だった分はデフォルトへ
            // 一度だけ戻して終わる (デフォルト単独では以後適用しない)。
            if !self.proc_applied.is_empty() {
                let default = self.prefs.default_profile.clone();
                let was_default = self.proc_applied == [default.clone()];
                self.proc_applied.clear();
                if !default.is_empty() && !was_default {
                    let res = self.apply_profile_named(&default);
                    let detail = if res.is_some() { "" } else { " (未検出)" };
                    self.toast(format!("復帰「{default}」{detail} — ルール解除"), false, cx);
                }
                cx.notify();
            }
            self.proc_fg = None;
            return;
        }
        let fg = foreground_app().filter(|s| !s.is_empty());
        if fg != self.proc_fg {
            self.proc_fg = fg;
            return;
        }
        let Some(fg) = fg else { return };
        let desired = desired_profiles(&self.prefs.app_rules, &self.prefs.default_profile, &fg);
        if desired == self.proc_applied {
            return;
        }
        let mut msgs: Vec<String> = vec![];
        for name in &desired {
            let res = self.apply_profile_named(name);
            let detail = match res {
                None => "未検出".to_string(),
                Some((sent, held, n)) => {
                    if held > 0 {
                        if sent > 0 {
                            format!("{sent}/{n} 件・残り予約")
                        } else {
                            format!("{n} 件を予約")
                        }
                    } else {
                        format!("{n} 件")
                    }
                }
            };
            msgs.push(format!("適用「{name}」{detail}"));
        }
        // 未検出のプロファイルも「適用済み」として記録する (毎 tick トーストを
        // 出し続けないため。作り直したら前面切替で拾う)。
        self.proc_applied = desired;
        if !msgs.is_empty() {
            self.toast(format!("{} — {fg}", msgs.join(" → ")), false, cx);
        }
        cx.notify();
    }

    /// ルールが今「適用中」か (UI の状態表示用): 有効で前面に一致し、
    /// そのプロファイルが適用済み列に入っている。
    pub fn app_rule_active(&self, idx: usize, fg: &str) -> bool {
        self.prefs.app_rules.get(idx).is_some_and(|r| {
            r.enabled && rule_matches(r, fg) && self.proc_applied.contains(&r.profile)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prefs::{Prefs, SavedProfile};

    fn rule(process: &str, profile: &str) -> AppRule {
        AppRule {
            process: process.into(),
            profile: profile.into(),
            enabled: true,
        }
    }

    #[test]
    fn rule_match_is_case_insensitive_substring() {
        assert!(rule_matches(
            &rule("valorant", "fps"),
            "valorant-win64-shipping.exe"
        ));
        assert!(rule_matches(&rule("VALORANT", "fps"), "valorant.exe"));
        assert!(rule_matches(&rule("notepad", "x"), "notepad.exe"));
        assert!(!rule_matches(&rule("valorant", "fps"), "chrome.exe"));
        assert!(!rule_matches(&rule("  ", "x"), "anything.exe"));
        assert!(!rule_matches(&rule("", "x"), ""));
    }

    #[test]
    fn prefs_profiles_roundtrip() {
        let mut p = Prefs::default();
        p.profiles.push(SavedProfile {
            name: "fps".into(),
            devices: vec![
                crate::prefs::ProfileTarget {
                    device: "dev0".into(),
                    changes: vec![devhub_core::Change::Profile(1)],
                },
                crate::prefs::ProfileTarget {
                    device: "dev1".into(),
                    changes: vec![],
                },
            ],
        });
        p.app_rules.push(rule("game.exe", "fps"));
        p.default_profile = "desk".into();
        let s = serde_json::to_string(&p).unwrap();
        let q: Prefs = serde_json::from_str(&s).unwrap();
        assert_eq!(q.profiles.len(), 1);
        assert_eq!(q.profiles[0].name, "fps");
        assert_eq!(q.profiles[0].devices.len(), 2);
        assert_eq!(q.profiles[0].devices[0].changes.len(), 1);
        assert_eq!(q.app_rules[0].process, "game.exe");
        assert_eq!(q.app_rules[0].profile, "fps");
        assert_eq!(q.default_profile, "desk");
    }

    #[test]
    fn prefs_old_single_device_profile_migrates() {
        // 旧形式 (device + changes 直書き) のプロファイルが devices に移行されること。
        let q: Prefs = serde_json::from_str(
            r#"{"profiles":[{"name":"fps","device":"dev0","changes":[{"Profile":1}]}]}"#,
        )
        .unwrap();
        assert_eq!(q.profiles.len(), 1);
        assert_eq!(q.profiles[0].devices.len(), 1);
        assert_eq!(q.profiles[0].devices[0].device, "dev0");
        assert_eq!(q.profiles[0].devices[0].changes.len(), 1);
    }

    #[test]
    fn prefs_old_file_without_new_fields_loads() {
        // 旧 prefs.json (profiles/app_rules 無し) が読めること。
        let q: Prefs = serde_json::from_str(r#"{"theme":"dark"}"#).unwrap();
        assert!(q.profiles.is_empty());
        assert!(q.app_rules.is_empty());
        assert_eq!(q.default_profile, "");
    }

    // ---------------- desired_profiles ----------------

    #[test]
    fn desired_match_then_default_fallback() {
        let rules = vec![rule("valorant", "fps")];
        assert_eq!(
            desired_profiles(&rules, "desk", "valorant.exe"),
            vec!["fps".to_string()]
        );
        // 一致なし → デフォルト。
        assert_eq!(
            desired_profiles(&rules, "desk", "chrome.exe"),
            vec!["desk".to_string()]
        );
        // デフォルトなし → 何もしない。
        assert!(desired_profiles(&rules, "", "chrome.exe").is_empty());
    }

    #[test]
    fn desired_no_rules_no_automation() {
        // ルールが無ければデフォルトがあっても適用しない。
        assert!(desired_profiles(&[], "desk", "chrome.exe").is_empty());
    }

    #[test]
    fn desired_app_to_app_direct_switch() {
        // 管理下 A → 管理下 B の直接切替は B の列だけになる (デフォルトを挟まない)。
        let rules = vec![rule("apex", "b_prof"), rule("valorant", "a_prof")];
        assert_eq!(
            desired_profiles(&rules, "desk", "valorant.exe"),
            vec!["a_prof".to_string()]
        );
        assert_eq!(
            desired_profiles(&rules, "desk", "apex.exe"),
            vec!["b_prof".to_string()]
        );
    }

    #[test]
    fn desired_multiple_rules_same_app_in_order_deduped() {
        // 同じアプリの複数ルールは並び順に全部、同名は先頭だけ。
        let rules = vec![
            rule("valorant", "fps"),
            rule("valorant", "fps-kbd"),
            rule("valorant", "fps"),
            rule("chrome", "browse"),
        ];
        assert_eq!(
            desired_profiles(&rules, "desk", "valorant.exe"),
            vec!["fps".to_string(), "fps-kbd".to_string()]
        );
    }

    #[test]
    fn desired_disabled_rule_falls_back_to_default() {
        // 無効化したルールは一致扱いにならず、デフォルトへ戻る。
        let mut r = rule("valorant", "fps");
        r.enabled = false;
        assert_eq!(
            desired_profiles(&[r], "desk", "valorant.exe"),
            vec!["desk".to_string()]
        );
    }

    #[test]
    fn desired_all_disabled_still_default() {
        // ルールが全部無効でも「ルールはある」のでデフォルトが効く
        // (全削除のときだけ自動化が止まる)。
        let mut r = rule("valorant", "fps");
        r.enabled = false;
        assert_eq!(
            desired_profiles(&[r], "desk", "anything.exe"),
            vec!["desk".to_string()]
        );
    }
}
