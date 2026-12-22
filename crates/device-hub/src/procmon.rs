//! アプリ連動 — フォアグラウンドの exe 名を見て、プリセットを自動適用する。
//!
//! 管理モデルはアプリ中心: `prefs.app_rules` の「アプリ → デバイスごとの
//! プリセット」と `prefs.default_presets` (デフォルト) を持つ (旧プロファイル
//! 参照は移行期間だけフォールバック)。~1 秒おきに前面 exe を評価し、
//! 「今あるべきアクション列」(一致したルールのプリセット、無ければデフォルト)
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
use crate::prefs::{AppRule, PresetRef};
use devhub_core::{Change, DeviceId, SettingValue};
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

/// 自動化で適用する 1 件。デバイスごとのプリセットが正で、旧プロファイルは
/// 移行期間だけ残す (ルールを編集するとプリセット形式になる)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoAction {
    Preset(PresetRef),
    Profile(String),
}

impl AutoAction {
    fn label(&self) -> String {
        match self {
            AutoAction::Preset(p) => format!("プリセット「{}」", p.preset),
            AutoAction::Profile(n) => format!("プロファイル「{n}」"),
        }
    }
}

/// ルール 1 件ぶんのアクション列。プリセットがあればそれを使い、無ければ
/// 旧プロファイル参照にフォールバックする。
fn rule_actions(rule: &AppRule) -> Vec<AutoAction> {
    if !rule.presets.is_empty() {
        rule.presets
            .iter()
            .cloned()
            .map(AutoAction::Preset)
            .collect()
    } else if !rule.profile.is_empty() {
        vec![AutoAction::Profile(rule.profile.clone())]
    } else {
        vec![]
    }
}

/// デフォルトのアクション列 (プリセット優先、無ければ旧プロファイル)。
fn default_actions(prefs: &crate::prefs::Prefs) -> Vec<AutoAction> {
    if !prefs.default_presets.is_empty() {
        prefs
            .default_presets
            .iter()
            .cloned()
            .map(AutoAction::Preset)
            .collect()
    } else if !prefs.default_profile.is_empty() {
        vec![AutoAction::Profile(prefs.default_profile.clone())]
    } else {
        vec![]
    }
}

/// 今あるべきアクション列 (純粋関数 — 副作用なし)。
///
/// 有効で前面に一致するルールのアクションを並び順に集め、重複は先頭だけ
/// 残す。一致が無ければデフォルト。ルールが 1 件も無ければ自動化そのものが
/// 無効なので空 (デフォルトだけでは適用しない)。
fn desired_actions(
    rules: &[AppRule],
    default: &[AutoAction],
    fg: &str,
) -> Vec<AutoAction> {
    if rules.is_empty() {
        return vec![];
    }
    let mut out: Vec<AutoAction> = vec![];
    for r in rules {
        if r.enabled && rule_matches(r, fg) {
            for a in rule_actions(r) {
                if !out.contains(&a) {
                    out.push(a);
                }
            }
        }
    }
    if out.is_empty() {
        out = default.to_vec();
    }
    out
}

/// 自動化の再適用判定用デバイス状態スナップショット。
#[derive(Default)]
pub struct ProcDeviceWatch {
    /// 前回 tick 時点の各デバイスの asleep 状態 (id → asleep)。
    /// `host_follow_watch` とは分離して管理し、互いに遷移を取りこぼさない。
    prev_asleep: std::collections::HashMap<String, bool>,
}

/// プリセット適用の変更列に、揮発性設定 (ポインタ速度・Fn 切替・
/// ボタン割り当て) を必ず含める。差分計算の元になる現在状態は起床・
/// 再接続直後だと古い値 (適用済みの値) のままのことがあり、差分なしと
/// 誤認して書き戻しが消えるため。揮発性設定は同じ値の書き込みを
/// 繰り返しても害はない。手動専用設定は含めない。
fn ensure_volatile_preset_changes(
    mut changes: Vec<Change>,
    volatile: &[(String, SettingValue)],
) -> Vec<Change> {
    for (id, value) in volatile {
        if crate::store::is_manual_only_setting(id)
            || !crate::store::is_volatile_setting(id)
        {
            continue;
        }
        if !changes
            .iter()
            .any(|c| matches!(c, Change::Setting { id: cid, .. } if cid == id))
        {
            changes.push(Change::Setting {
                id: id.clone(),
                value: value.clone(),
            });
        }
    }
    changes
}

/// デバイス一覧の変化から、自動化の適用済み状態 (`proc_applied`) を
/// クリアして再適用すべきかを判定し、`prev_asleep` を更新する。
///
/// 再適用する条件:
/// - 以前見ていなかった起きているデバイス id が現れた (再接続・ホスト切替復帰等)。
/// - 既存デバイスが `asleep: true -> false` に遷移した (休眠→覚醒)。
/// 消えたデバイス id はマップから外す (再出現時に新規として検知するため)。
pub fn should_reapply_automation(
    prev_asleep: &mut std::collections::HashMap<String, bool>,
    devices: &[(String, bool)],
) -> bool {
    let mut reapply = false;
    let mut next = std::collections::HashMap::with_capacity(devices.len());
    for (id, asleep) in devices {
        match prev_asleep.get(id) {
            None if !*asleep => reapply = true,
            Some(true) if !*asleep => reapply = true,
            _ => {}
        }
        next.insert(id.clone(), *asleep);
    }
    *prev_asleep = next;
    reapply
}

/// 自動化再適用の 60 秒ゲート判定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReapplyDecision {
    /// 再適用の要求なし。
    None,
    /// 今すぐ再適用してよい。
    Apply,
    /// 60 秒経過まで保留する。
    Defer,
}

/// 自動化の再適用要求を 60 秒に 1 回へ制限する純関数。
///
/// `requested` はこの tick で新たに来た要求 (デバイスの休眠復帰・再接続・
/// PC 復帰の強制要求)、`pending` は前回 60 秒以内で保留した要求。
/// 保留中は要求が無い tick でも期限が来れば実行する。
fn should_run_reapply(
    last: Option<std::time::Instant>,
    now: std::time::Instant,
    requested: bool,
    pending: bool,
) -> ReapplyDecision {
    if !requested && !pending {
        return ReapplyDecision::None;
    }
    let due = match last {
        Some(at) => now.duration_since(at) >= std::time::Duration::from_secs(60),
        None => true,
    };
    if due {
        ReapplyDecision::Apply
    } else {
        ReapplyDecision::Defer
    }
}

/// Easy-Switch 連動の消失推測の監視状態。
///
/// MX Ergo のような機種は Easy-Switch ボタンが 0x1B04 のコントロールに無く、
/// 0x1814 の切替通知も出さない (announces なし) ため、ボタン押下そのものは
/// 拾えない。代わりに「直前までカーソルが動いていたのにマウスが突然
/// 応答しなくなった」ことを切替と推測する。スリープは無操作が続いた後に
/// 入るので、カーソル移動が最近ならスリープではない、という切り分け。
/// 推測が外れる場合 (電源 OFF 等) に備え、連動トグルで切れるようにしてある。
#[derive(Default)]
pub struct HostFollowWatch {
    /// 前回 tick のカーソル位置。
    cursor: Option<(i32, i32)>,
    /// 最後にカーソルが動いた時刻。
    last_cursor_move: Option<std::time::Instant>,
    /// デバイスごとの前回 asleep 状態 (遷移検知用)。
    prev_asleep: std::collections::HashMap<String, bool>,
    /// 推測した切替の保留 (マウス id, 切替先, 実行時刻)。
    /// 保留中にマウスが戻ったら取り消す。
    pending: Option<(String, u8, std::time::Instant)>,
}

/// カーソル位置 (Windows のみ。それ以外は None で推測は働かない)。
#[cfg(windows)]
fn cursor_pos() -> Option<(i32, i32)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut pt = POINT::default();
    unsafe { GetCursorPos(&mut pt).ok()? };
    Some((pt.x, pt.y))
}

#[cfg(not(windows))]
fn cursor_pos() -> Option<(i32, i32)> {
    None
}

/// 消失推測で切替とみなす「最後のカーソル移動からの経過」の上限。
/// 消失検知自体に起床ポーリング (2 秒 × 2 回) の遅れがあるため長めに取る。
const HOST_FOLLOW_MOVE_WINDOW: std::time::Duration = std::time::Duration::from_secs(20);
/// 推測してから実際にキーボードを切り替えるまでの待ち (復帰したら取消)。
const HOST_FOLLOW_CONFIRM_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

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
        // 旧プロファイルに手動専用設定が混入していても書き戻さない。
        let changes = crate::store::strip_manual_only(changes);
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
        // 保留プリセット: 受理可能になったら差分を計算して適用する。
        if !self.proc_pending_presets.is_empty() {
            let pending = std::mem::take(&mut self.proc_pending_presets);
            for p in pending {
                let id = DeviceId(p.device.clone());
                if self.device_applyable(&id) {
                    let _ = self.apply_preset_ref(&p);
                } else {
                    // 未接続だったデバイスが後から挿された → セッションを開く。
                    if self.hub.session(&id).is_none()
                        && self.hub.devices.iter().any(|d| d.id == id && d.supported)
                    {
                        self.hub.open(&id, false);
                    }
                    self.proc_pending_presets.push(p);
                }
            }
        }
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
                    format!("予約していた自動化分を適用しました ({did})"),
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

    /// プリセット参照を対象デバイスへ適用する。
    /// 戻り値は (送れた件数, 保留した件数, 全件数)。プリセットが読めなければ None。
    fn apply_preset_ref(&mut self, p: &PresetRef) -> Option<(usize, usize, usize)> {
        let id = DeviceId(p.device.clone());
        // セッションを開けるなら開く。未接続/未 ready なら保留へ回す
        // (差分は現在値が読めてから計算する)。
        if self.hub.session(&id).is_none()
            && self.hub.devices.iter().any(|d| d.id == id && d.supported)
        {
            self.hub.open(&id, false);
        }
        let preset = crate::presets::list(&p.model)
            .into_iter()
            .find(|x| x.name == p.preset)?;
        let mut target = crate::presets::load(&preset).ok()?;
        if !self.device_applyable(&id) {
            if !self.proc_pending_presets.contains(p) {
                self.proc_pending_presets.push(p.clone());
            }
            return Some((0, 1, 1));
        }
        let (caps, cur) = {
            let s = self.hub.session(&id)?;
            (s.caps.clone()?, s.state.clone()?)
        };
        if crate::store::state_compatible(&caps, &target).is_err() {
            return None;
        }
        // プリセットは現在選択中の構成へだけ反映する (手動適用と同じ)。
        // 永続割り当て・接続先・キー無効化は diff_changes が除外する。
        target.profile.active = cur.profile.active;
        // 揮発性設定は現在状態が古くても必ず書き戻す (起床・再接続直後の
        // 差分なし誤認を防ぐ。ポインタ速度だけでなく割り当て・Fn 切替も)。
        let volatile: Vec<(String, SettingValue)> = target
            .settings
            .iter()
            .filter(|(id, _)| {
                crate::store::is_volatile_setting(id) && caps.setting(id).is_some()
            })
            .map(|(id, v)| (id.clone(), v.clone()))
            .collect();
        let changes = ensure_volatile_preset_changes(
            crate::store::diff_changes(&caps, &cur, &target),
            &volatile,
        );
        let n = changes.len();
        let (sent, held) = self.apply_changes(&id, changes);
        Some((sent, held, n))
    }

    /// 旧プロファイル名で適用 (バンドル全体を全対象デバイスへ流す)。
    /// 戻り値は (送れた件数, 保留した件数, 全件数)。見つからなければ None。
    fn apply_profile_named(&mut self, name: &str) -> Option<(usize, usize, usize)> {
        let Some(profile) = self
            .prefs
            .profiles
            .iter()
            .find(|p| p.name == name)
            .cloned()
        else {
            // 旧プロファイルが無い場合、同名のプリセットがあればそれを
            // 各デバイスへ適用する (移行支援)。プリセット形式へ移行した
            // 後も自動化ルールが旧プロファイル名を指したままだと、起床・
            // 接続先切替の再適用が空振りして全体が反映されなかった。
            let mut refs: Vec<PresetRef> = Vec::new();
            for d in &self.hub.devices {
                if crate::presets::list(&d.model)
                    .iter()
                    .any(|x| x.name == name)
                {
                    refs.push(PresetRef {
                        device: d.id.0.clone(),
                        model: d.model.clone(),
                        preset: name.to_string(),
                    });
                }
            }
            if refs.is_empty() {
                crate::store::diag_log(&format!(
                    "automation profile not found (no same-name preset): {name}"
                ));
                return None;
            }
            crate::store::diag_log(&format!(
                "automation profile {name} migrated to {} same-name preset(s)",
                refs.len()
            ));
            let (mut sent, mut held, mut n) = (0usize, 0usize, 0usize);
            for r in &refs {
                if let Some((s2, h2, n2)) = self.apply_preset_ref(r) {
                    sent += s2;
                    held += h2;
                    n += n2;
                }
            }
            return Some((sent, held, n));
        };
        let (mut sent, mut held, mut n) = (0usize, 0usize, 0usize);
        for t in &profile.devices {
            let id = DeviceId(t.device.clone());
            if self.hub.session(&id).is_none()
                && self.hub.devices.iter().any(|d| d.id == id && d.supported)
            {
                self.hub.open(&id, false);
            }
            let changes = crate::store::strip_manual_only(t.changes.clone());
            n += changes.len();
            let (s, h) = self.apply_changes(&id, changes);
            sent += s;
            held += h;
        }
        Some((sent, held, n))
    }

    fn apply_action(&mut self, action: &AutoAction) -> Option<(usize, usize, usize)> {
        match action {
            AutoAction::Preset(p) => self.apply_preset_ref(p),
            AutoAction::Profile(n) => self.apply_profile_named(n),
        }
    }

    /// Easy-Switch 連動の消失推測 (proc_tick から ~1 秒おき)。
    ///
    /// 通知 (0x1814) を出す機種は store 側で即時連動する。ここでは通知を
    /// 出さない機種向けに、マウスの突然の消失を推測で拾う:
    /// - 接続先が 2 つだけのマウス (切替先が一意に決まる) が対象。
    /// - 起きていたマウスが応答しなくなり、かつ直近
    ///   `HOST_FOLLOW_MOVE_WINDOW` 以内にカーソルが動いていたら切替と推測。
    ///   スリープは無操作の後にしか入らないので、移動直後の消失は
    ///   切替 (または電源 OFF) のはず。
    /// - 推測後 `HOST_FOLLOW_CONFIRM_WAIT` 待って、戻ってこなければ
    ///   キーボードを同じ番号の接続先へ切り替える (ペアリング済み確認は
    ///   ドライバのガードが行う)。
    fn host_follow_tick(&mut self, cx: &mut Context<Self>) {
        let now = std::time::Instant::now();
        if let Some(pos) = cursor_pos() {
            if self.host_follow_watch.cursor.is_some_and(|c| c != pos) {
                self.host_follow_watch.last_cursor_move = Some(now);
            }
            self.host_follow_watch.cursor = Some(pos);
        }
        if !self.hub.host_follow {
            self.host_follow_watch.pending = None;
            // 遷移の基準だけは追い続ける (ON にした瞬間に誤検知しない)。
            for d in &self.hub.devices {
                self.host_follow_watch
                    .prev_asleep
                    .insert(d.id.0.clone(), d.asleep);
            }
            return;
        }
        // 保留中の推測: マウスが戻ったら取消、期限が来たらキーボードを切替。
        if let Some((mid, target, at)) = self.host_follow_watch.pending.clone() {
            let back = self
                .hub
                .devices
                .iter()
                .any(|d| d.id.0 == mid && !d.asleep);
            if back {
                self.host_follow_watch.pending = None;
            } else if now >= at {
                self.host_follow_watch.pending = None;
                let mut followed = 0usize;
                for d in self.hub.devices.clone() {
                    if d.kind != devhub_core::DeviceKind::Keyboard {
                        continue;
                    }
                    let has = self
                        .hub
                        .session(&d.id)
                        .and_then(|s| s.caps.as_ref())
                        .is_some_and(|c| c.setting("host_switch").is_some());
                    if has {
                        self.hub.apply(
                            &d.id,
                            Change::Setting {
                                id: "host_switch".into(),
                                value: devhub_core::SettingValue::Choice(target as i64),
                            },
                        );
                        followed += 1;
                    }
                }
                if followed > 0 {
                    self.toast(
                        format!(
                            "マウスの接続先切替を検知: キーボードも接続先{}へ切り替えます",
                            target + 1
                        ),
                        false,
                        cx,
                    );
                }
            }
        }
        // 消失遷移の検知。
        let moved_recently = self
            .host_follow_watch
            .last_cursor_move
            .is_some_and(|t| now.duration_since(t) <= HOST_FOLLOW_MOVE_WINDOW);
        for d in self.hub.devices.clone() {
            let prev = self
                .host_follow_watch
                .prev_asleep
                .insert(d.id.0.clone(), d.asleep);
            if d.kind != devhub_core::DeviceKind::Mouse || !d.asleep || prev != Some(false) {
                continue;
            }
            if !moved_recently || self.host_follow_watch.pending.is_some() {
                continue;
            }
            // 接続先が 2 つで現在値が分かっているマウスだけ (切替先が一意)。
            let Some(s) = self.hub.session(&d.id) else {
                continue;
            };
            let (Some(caps), Some(state)) = (s.caps.as_ref(), s.state.as_ref()) else {
                continue;
            };
            let Some(spec) = caps.setting("host_switch") else {
                continue;
            };
            let devhub_core::SettingKind::Choice { options } = &spec.kind else {
                continue;
            };
            if options.len() != 2 {
                continue;
            }
            let Some(cur) = state.settings.get("host_switch") else {
                continue;
            };
            let cur = cur.as_choice();
            if !(0..2).contains(&cur) {
                continue;
            }
            let target = (1 - cur) as u8;
            self.host_follow_watch.pending =
                Some((d.id.0.clone(), target, now + HOST_FOLLOW_CONFIRM_WAIT));
        }
    }

    /// ~1 秒おきに呼ぶ。フォアグラウンド遷移でプリセットを適用する。
    ///
    /// - 前面 exe の解決に失敗した tick は遷移評価しない (権限の高い窓などで
    ///   None になると全ルールが「離脱」と誤判定されてデフォルトを書き込むのを防ぐ)。
    /// - 前面が 2 tick 連続で同じときだけ評価する (alt-tab を速く往復した
    ///   中間状態へ EEPROM 書き込みをしない = フラッシュ保護)。
    /// - あるべきアクション列が前回適用分と変わったときだけ、その列を順に適用する
    ///   (アプリ A → アプリ B の直接切替でも B の列がそのまま勝つ)。
    pub fn proc_tick(&mut self, cx: &mut Context<Self>) {
        self.host_follow_tick(cx);
        self.proc_drain(cx);
        let snap: Vec<(String, bool)> = self
            .hub
            .devices
            .iter()
            .map(|d| (d.id.0.clone(), d.asleep))
            .collect();
        let device_reapply =
            should_reapply_automation(&mut self.proc_device_watch.prev_asleep, &snap);
        if self.prefs.app_rules.is_empty() {
            // ルール全削除 = 管理下から外れた。適用中だった分はデフォルトへ
            // 一度だけ戻して終わる (デフォルト単独では以後適用しない)。
            if !self.proc_applied.is_empty() {
                let default = default_actions(&self.prefs);
                let was_default = self.proc_applied == default;
                self.proc_applied.clear();
                self.proc_pending_presets.clear();
                if !default.is_empty() && !was_default {
                    for a in &default {
                        let _ = self.apply_action(a);
                    }
                    self.toast("デフォルトへ復帰 — ルール解除".to_string(), false, cx);
                }
                cx.notify();
            }
            self.proc_fg = None;
            self.proc_force_reapply = false;
            self.proc_reapply_pending = false;
            return;
        }
        // 休眠→覚醒・再接続・ホスト切替復帰・PC 復帰では設定が戻っている
        // 可能性があるため、現在の前面ルールを再適用させる。但し実機が
        // asleep を往復して 15 秒ごとに再適用されるのを防ぐため 60 秒に
        // 1 回へ制限し、間隔内の要求は保留して期限後に実行する。
        let now = std::time::Instant::now();
        let forced = std::mem::take(&mut self.proc_force_reapply);
        let decision = should_run_reapply(
            self.proc_reapply_last,
            now,
            device_reapply || forced,
            self.proc_reapply_pending,
        );
        match decision {
            ReapplyDecision::Apply => {
                self.proc_reapply_last = Some(now);
                self.proc_reapply_pending = false;
                self.proc_applied.clear();
                self.proc_failed = None;
            }
            ReapplyDecision::Defer => {
                self.proc_reapply_pending = true;
            }
            ReapplyDecision::None => {}
        }
        let fg = foreground_app().filter(|s| !s.is_empty());
        if fg != self.proc_fg {
            self.proc_fg = fg;
            return;
        }
        let Some(fg) = fg else { return };
        let default = default_actions(&self.prefs);
        let desired = desired_actions(&self.prefs.app_rules, &default, &fg);
        if desired == self.proc_applied {
            return;
        }
        // 直前に未検出で失敗した列は 30 秒あけて再試行する (毎 tick の
        // トースト連打を防ぎつつ、プリセットを作り直したら拾えるように)。
        if let Some((failed, at)) = &self.proc_failed {
            if *failed == desired && at.elapsed() < std::time::Duration::from_secs(30) {
                return;
            }
        }
        // 遷移したら、前の遷移で保留したプリセットは捨てる (古い適用をしない)。
        self.proc_pending_presets.clear();
        let mut msgs: Vec<String> = vec![];
        let mut any_missing = false;
        for action in &desired {
            let res = self.apply_action(action);
            let detail = match res {
                None => {
                    any_missing = true;
                    "未検出 (自動化の設定を確認してください)".to_string()
                }
                Some((sent, held, n)) => {
                    if held > 0 {
                        if sent > 0 {
                            format!("{sent}/{n} 件・残り予約")
                        } else {
                            "予約".to_string()
                        }
                    } else {
                        format!("{n} 件")
                    }
                }
            };
            msgs.push(format!("適用{} {detail}", action.label()));
        }
        if any_missing {
            // 未検出を「適用済み」にしない。記録すると起床・接続先切替の
            // 再適用でも空振りが確定してしまう。30 秒あけて再試行する。
            self.proc_failed = Some((desired.clone(), std::time::Instant::now()));
            crate::store::diag_log(&format!(
                "automation action missing, will retry: {msgs:?}"
            ));
        } else {
            self.proc_failed = None;
            self.proc_applied = desired;
            // 現在の desired を書き込んだので、保留中の再適用は不要。
            self.proc_reapply_pending = false;
            // 前面アプリ遷移の適用時刻も記録し、直後の再適用要求を
            // 60 秒ゲートで抑える。
            self.proc_reapply_last = Some(std::time::Instant::now());
        }
        if !msgs.is_empty() {
            self.toast(format!("{} — {fg}", msgs.join(" → ")), false, cx);
        }
        cx.notify();
    }

    /// ルールが今「適用中」か (UI の状態表示用): 有効で前面に一致し、
    /// そのアクションが適用済み列に入っている。
    pub fn app_rule_active(&self, idx: usize, fg: &str) -> bool {
        self.prefs.app_rules.get(idx).is_some_and(|r| {
            r.enabled
                && rule_matches(r, fg)
                && rule_actions(r)
                    .iter()
                    .any(|a| self.proc_applied.contains(a))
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
            presets: vec![],
            profile: profile.into(),
            enabled: true,
        }
    }

    fn preset_rule(process: &str, device: &str, preset: &str) -> AppRule {
        AppRule {
            process: process.into(),
            presets: vec![PresetRef {
                device: device.into(),
                model: "mx-ergo".into(),
                preset: preset.into(),
            }],
            profile: String::new(),
            enabled: true,
        }
    }

    fn prof(name: &str) -> AutoAction {
        AutoAction::Profile(name.into())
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
        assert!(q.default_presets.is_empty());
    }

    // ---------------- desired_actions ----------------

    #[test]
    fn desired_match_then_default_fallback() {
        let rules = vec![rule("valorant", "fps")];
        let default = vec![prof("desk")];
        assert_eq!(
            desired_actions(&rules, &default, "valorant.exe"),
            vec![prof("fps")]
        );
        // 一致なし → デフォルト。
        assert_eq!(
            desired_actions(&rules, &default, "chrome.exe"),
            vec![prof("desk")]
        );
        // デフォルトなし → 何もしない。
        assert!(desired_actions(&rules, &[], "chrome.exe").is_empty());
    }

    #[test]
    fn desired_no_rules_no_automation() {
        // ルールが無ければデフォルトがあっても適用しない。
        assert!(desired_actions(&[], &[prof("desk")], "chrome.exe").is_empty());
    }

    #[test]
    fn desired_preset_rule_per_device() {
        // デバイスごとのプリセットがそのままアクションになる。
        let mut r = preset_rule("game", "mouse", "fps");
        r.presets.push(PresetRef {
            device: "kbd".into(),
            model: "ergo-k860".into(),
            preset: "fps-kbd".into(),
        });
        let default = vec![AutoAction::Preset(PresetRef {
            device: "mouse".into(),
            model: "mx-ergo".into(),
            preset: "normal".into(),
        })];
        let got = desired_actions(&[r], &default, "game.exe");
        assert_eq!(got.len(), 2);
        assert!(matches!(&got[0], AutoAction::Preset(p) if p.preset == "fps"));
        assert!(matches!(&got[1], AutoAction::Preset(p) if p.device == "kbd"));
        // 一致なし → デフォルトのプリセット。
        assert_eq!(
            desired_actions(&[preset_rule("game", "mouse", "fps")], &default, "chrome.exe"),
            default
        );
    }

    #[test]
    fn desired_app_to_app_direct_switch() {
        let rules = vec![rule("apex", "b_prof"), rule("valorant", "a_prof")];
        let default = vec![prof("desk")];
        assert_eq!(
            desired_actions(&rules, &default, "valorant.exe"),
            vec![prof("a_prof")]
        );
        assert_eq!(
            desired_actions(&rules, &default, "apex.exe"),
            vec![prof("b_prof")]
        );
    }

    #[test]
    fn desired_multiple_rules_same_app_in_order_deduped() {
        let rules = vec![
            rule("valorant", "fps"),
            rule("valorant", "fps-kbd"),
            rule("valorant", "fps"),
            rule("chrome", "browse"),
        ];
        assert_eq!(
            desired_actions(&rules, &[prof("desk")], "valorant.exe"),
            vec![prof("fps"), prof("fps-kbd")]
        );
    }

    #[test]
    fn desired_disabled_rule_falls_back_to_default() {
        let mut r = rule("valorant", "fps");
        r.enabled = false;
        assert_eq!(
            desired_actions(&[r], &[prof("desk")], "valorant.exe"),
            vec![prof("desk")]
        );
    }

    #[test]
    fn desired_all_disabled_still_default() {
        let mut r = rule("valorant", "fps");
        r.enabled = false;
        assert_eq!(
            desired_actions(&[r], &[prof("desk")], "anything.exe"),
            vec![prof("desk")]
        );
    }

    #[test]
    fn ensure_volatile_preset_changes_always_writes_volatile() {
        // 現在状態が古い (差分なし) でも揮発性設定は全部書く。
        let volatile = vec![
            ("pointer_speed".to_string(), SettingValue::Num(3.0)),
            ("reprog_0053".to_string(), SettingValue::Choice(0x800d)),
            ("fn_swap".to_string(), SettingValue::Bool(true)),
            // 手動専用は混ぜない。
            ("persist_0053".to_string(), SettingValue::Choice(-1)),
            ("host_switch".to_string(), SettingValue::Choice(1)),
        ];
        let out = ensure_volatile_preset_changes(vec![], &volatile);
        assert_eq!(out.len(), 3);
        assert!(out.iter().any(|c| matches!(
            c,
            Change::Setting { id, value } if id == "pointer_speed" && value.as_num() == 3.0
        )));
        assert!(out.iter().any(|c| matches!(
            c,
            Change::Setting { id, .. } if id == "reprog_0053"
        )));
        // 既に差分に含まれていれば重複させない。
        let existing = Change::Setting {
            id: "pointer_speed".into(),
            value: SettingValue::Num(3.0),
        };
        let out = ensure_volatile_preset_changes(vec![existing], &volatile);
        assert_eq!(out.len(), 3);
        // 揮発性設定が無ければ何も足さない。
        let out = ensure_volatile_preset_changes(vec![], &[]);
        assert!(out.is_empty());
    }

    #[test]
    fn reapply_gate_applies_first_defers_flap_and_fires_pending_after_60s() {
        let t0 = std::time::Instant::now();
        // 要求が無ければ何もしない。
        assert_eq!(
            should_run_reapply(None, t0, false, false),
            ReapplyDecision::None
        );
        // 最初の要求は即実行。
        assert_eq!(
            should_run_reapply(None, t0, true, false),
            ReapplyDecision::Apply
        );
        // 60 秒以内の再要求は保留。
        assert_eq!(
            should_run_reapply(Some(t0), t0 + std::time::Duration::from_secs(10), true, false),
            ReapplyDecision::Defer
        );
        // 保留中は新しい遷移が無くても期限内は待ち、60 秒で実行する。
        assert_eq!(
            should_run_reapply(Some(t0), t0 + std::time::Duration::from_secs(59), false, true),
            ReapplyDecision::Defer
        );
        assert_eq!(
            should_run_reapply(Some(t0), t0 + std::time::Duration::from_secs(60), false, true),
            ReapplyDecision::Apply
        );
        // 保留が無く要求も無ければ 60 秒を過ぎていても実行しない。
        assert_eq!(
            should_run_reapply(Some(t0), t0 + std::time::Duration::from_secs(60), false, false),
            ReapplyDecision::None
        );
        // 60 秒経過後の新しい要求は即実行。
        assert_eq!(
            should_run_reapply(Some(t0), t0 + std::time::Duration::from_secs(60), true, false),
            ReapplyDecision::Apply
        );
    }

    #[test]
    fn automation_reapply_on_wake_and_reconnect() {
        let mut prev = std::collections::HashMap::new();
        // 初回: 起きているマウスが出現 → true。
        assert!(should_reapply_automation(&mut prev, &[("m1".into(), false)]));
        // 変化なし → false。
        assert!(!should_reapply_automation(&mut prev, &[("m1".into(), false)]));
        // スリープ入り → false。
        assert!(!should_reapply_automation(&mut prev, &[("m1".into(), true)]));
        // 休眠→覚醒 → true。
        assert!(should_reapply_automation(&mut prev, &[("m1".into(), false)]));
        // スリープ中のまま新規出現 → まだ書けないので false、記録は保持。
        assert!(!should_reapply_automation(
            &mut prev,
            &[("m1".into(), false), ("k1".into(), true)]
        ));
        // その新規デバイスが起床 → true。
        assert!(should_reapply_automation(
            &mut prev,
            &[("m1".into(), false), ("k1".into(), false)]
        ));
        // 切断 (m1 消失) → false、マップから外れる。
        assert!(!should_reapply_automation(&mut prev, &[("k1".into(), false)]));
        // 再接続 (m1 再出現) → true。
        assert!(should_reapply_automation(
            &mut prev,
            &[("k1".into(), false), ("m1".into(), false)]
        ));
    }
}
