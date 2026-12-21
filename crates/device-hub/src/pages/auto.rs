//! 自動化 — アプリ連動ルールと、設定プロファイルの録画/適用。
//!
//! - アプリ連動: 登録したアプリがフォアグラウンドの間、デバイスごとに選んだ
//!   プリセットを適用し、それ以外はデフォルトのプリセットに戻す
//!   (procmon.rs が ~1 秒おきに評価)。
//! - プロファイル: デバイス画面での変更を `Change` 列として録画し、ワンクリックで
//!   再生する (手動適用用。自動化の選択肢はプリセット)。

use crate::app::Shell;
use crate::prefs::SavedProfile;
use crate::ui::{self, Btn};
use crate::{procmon, theme};
use devhub_core::DeviceId;
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::rc::Rc;

/// 新規プロファイル/ルール作成フォームの選択状態。
pub struct AutoForm {
    /// 新規プロファイルの対象デバイス (対応デバイス一覧の index、複数選択)。
    pub new_devs: std::collections::BTreeSet<usize>,
    /// ルールフォームのプリセット選択 (デバイス id → プリセット名)。
    pub rule_presets: std::collections::BTreeMap<String, String>,
    /// 編集中のルール (Some ならフォームは更新モード)。
    pub edit_rule: Option<usize>,
    /// 「選んで適用」を開いているプロファイル。
    pub apply_pick: Option<usize>,
    /// 「選んで適用」で選択中の対象デバイス (プロファイル内の index)。
    pub apply_sel: std::collections::BTreeSet<usize>,
}

impl Default for AutoForm {
    fn default() -> Self {
        Self {
            new_devs: std::collections::BTreeSet::new(),
            rule_presets: std::collections::BTreeMap::new(),
            edit_rule: None,
            apply_pick: None,
            apply_sel: std::collections::BTreeSet::new(),
        }
    }
}

/// 対応デバイスの一覧 (サイドバーと同じ並び・表示名・機種識別子)。
fn dev_list(shell: &Shell) -> Vec<(DeviceId, String, String)> {
    let mut devices = shell.hub.devices.clone();
    devices.sort_by_key(|d| {
        (
            !d.supported,
            d.kind != devhub_core::DeviceKind::Mouse,
            d.name.clone(),
        )
    });
    devices
        .into_iter()
        .filter(|d| d.supported)
        .map(|d| {
            let name = shell
                .prefs
                .nicknames
                .get(&d.id.0)
                .cloned()
                .unwrap_or_else(|| d.name.clone());
            (d.id, name, d.model)
        })
        .collect()
}

/// デバイス 1 台分のプリセット選択肢 (「なし」+ その機種のプリセット)。
/// 現在値が削除済みプリセットなら「(未検出)」として末尾に残す。
/// 戻り値は (表示ラベル, 値 (None = なし), 選択 index)。
fn preset_items(
    model: &str,
    current: Option<&str>,
) -> (Vec<String>, Vec<Option<String>>, usize) {
    let mut labels = vec!["なし".to_string()];
    let mut values: Vec<Option<String>> = vec![None];
    for pr in crate::presets::list(model) {
        labels.push(pr.name.clone());
        values.push(Some(pr.name));
    }
    if let Some(cur) = current {
        if !values.iter().any(|v| v.as_deref() == Some(cur)) {
            labels.push(format!("{cur} (未検出)"));
            values.push(Some(cur.to_string()));
        }
    }
    let sel = values
        .iter()
        .position(|v| v.as_deref() == current)
        .unwrap_or(0);
    (labels, values, sel)
}

/// 選択チップの行 (デバイス/プロファイル選択用)。
fn chips_row(
    id_prefix: &str,
    items: &[String],
    sel: usize,
    cx: &mut Context<Shell>,
    on: Rc<dyn Fn(&mut Shell, usize, &mut Context<Shell>)>,
) -> Div {
    chips_row_impl(id_prefix, items, |i| i == sel, cx, on)
}

/// 複数選択チップの行 (新規プロファイルの対象デバイス用)。
fn chips_row_multi(
    id_prefix: &str,
    items: &[String],
    sel: &std::collections::BTreeSet<usize>,
    cx: &mut Context<Shell>,
    on: Rc<dyn Fn(&mut Shell, usize, &mut Context<Shell>)>,
) -> Div {
    chips_row_impl(id_prefix, items, |i| sel.contains(&i), cx, on)
}

fn chips_row_impl(
    id_prefix: &str,
    items: &[String],
    is_sel: impl Fn(usize) -> bool,
    cx: &mut Context<Shell>,
    on: Rc<dyn Fn(&mut Shell, usize, &mut Context<Shell>)>,
) -> Div {
    let p = theme::pal();
    let mut row = div().flex().flex_wrap().gap(px(6.));
    for (i, label) in items.iter().enumerate() {
        let on_i = is_sel(i);
        let on2 = on.clone();
        row = row.child(
            div()
                .id(ElementId::Name(format!("{id_prefix}-{i}").into()))
                .px(px(10.))
                .py(px(5.))
                .rounded(px(8.))
                .cursor_pointer()
                .text_size(px(12.))
                .font_weight(if on_i {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(if on_i { p.on_accent } else { p.sub })
                .bg(if on_i {
                    theme::accent_grad()
                } else {
                    theme::alpha(p.faint, 0.08).into()
                })
                .border_1()
                .border_color(if on_i { p.accent } else { p.hair })
                .hover(|s| s.bg(theme::alpha(p.faint, 0.16)))
                .child(label.clone())
                .on_click(cx.listener(move |this, _, _, cx| on2(this, i, cx))),
        );
    }
    row
}

impl Shell {
    /// 保存プロファイルを今すぐ適用する (受理できない分は保留キューへ)。
    /// 対象デバイスが複数あるバンドルは全デバイスへ流す。
    pub fn apply_profile(&mut self, pi: usize, cx: &mut Context<Self>) {
        self.apply_profile_sel(pi, None, cx);
    }

    /// 保存プロファイルを適用する。`sel` が Some なら、対象デバイスの
    /// index が含まれる分だけ流す (「選んで適用」用)。
    pub fn apply_profile_sel(
        &mut self,
        pi: usize,
        sel: Option<&std::collections::BTreeSet<usize>>,
        cx: &mut Context<Self>,
    ) {
        let Some(p) = self.prefs.profiles.get(pi).cloned() else {
            return;
        };
        if p.devices.is_empty() {
            self.toast("対象デバイスがありません", true, cx);
            return;
        }
        if sel.is_some_and(|s| s.is_empty()) {
            self.toast("適用するデバイスが選択されていません", true, cx);
            return;
        }
        let (mut sent, mut held, mut n) = (0usize, 0usize, 0usize);
        for (ti, t) in p.devices.iter().enumerate() {
            if let Some(s) = sel {
                if !s.contains(&ti) {
                    continue;
                }
            }
            let id = DeviceId(t.device.clone());
            if self.hub.session(&id).is_none()
                && self.hub.devices.iter().any(|d| d.id == id && d.supported)
            {
                self.hub.open(&id, false);
            }
            n += t.changes.len();
            // 未接続・未読込の分は保留キューへ積まれる (再接続後に drain)。
            let (s, h) = self.apply_changes(&id, t.changes.clone());
            sent += s;
            held += h;
        }
        let msg = if held > 0 {
            format!(
                "プロファイル「{}」: {sent}/{n} 件を適用、{held} 件を予約",
                p.name
            )
        } else {
            format!("プロファイル「{}」を適用 ({n} 件)", p.name)
        };
        self.toast(msg, false, cx);
        cx.notify();
    }

    /// デバイスの現在の設定をプロファイルへ記録する (スナップショット)。
    /// 読み込み済みの対象デバイスそれぞれの現在値を、対応する変更列へ入れる。
    /// キー割り当て/ボタン/マクロ等の構造系は含まない (snapshot_changes 参照)。
    pub fn capture_profile(&mut self, pi: usize, cx: &mut Context<Self>) {
        let Some(prof) = self.prefs.profiles.get(pi).cloned() else {
            return;
        };
        let (mut got, mut total, mut skipped) = (0usize, 0usize, 0usize);
        for t in &prof.devices {
            let Some(s) = self.hub.session(&DeviceId(t.device.clone())) else {
                skipped += 1;
                continue;
            };
            let (Some(caps), Some(state)) = (s.caps.as_ref(), s.state.as_ref()) else {
                skipped += 1;
                continue;
            };
            let changes = crate::store::snapshot_changes(caps, state);
            total += changes.len();
            got += 1;
            if let Some(p) = self.prefs.profiles.get_mut(pi) {
                if let Some(t2) = p.devices.iter_mut().find(|x| x.device == t.device) {
                    t2.changes = changes;
                }
            }
        }
        if got == 0 {
            self.toast("対象デバイスを開いて読み込んでから使えます", true, cx);
            return;
        }
        self.prefs.save();
        let msg = if skipped > 0 {
            format!(
                "「{}」に現在の設定を記録 ({got} 台・{total} 件・{skipped} 台は未読込で据え置き)",
                prof.name
            )
        } else {
            format!("「{}」に現在の設定を記録 ({total} 件)", prof.name)
        };
        self.toast(msg, false, cx);
        cx.notify();
    }

    pub fn page_auto(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = theme::pal();
        let devs = dev_list(self);
        let fg_now = procmon::foreground_app().unwrap_or_else(|| "(不明)".into());
        let running = procmon::running_apps();
        let running_set: std::collections::HashSet<String> =
            running.iter().map(|(e, _)| e.clone()).collect();
        let mut page = div().flex().flex_col().gap(px(14.)).w_full();

        // ================= プロファイル =================
        let mut prof_body = ui::body();
        if self.prefs.profiles.is_empty() {
            prof_body = prof_body.child(ui::faint(
                "プロファイルはまだありません。下のフォームで作成するか、デバイス画面で「録画」を開始してください。",
            ));
        }
        for (i, prof) in self.prefs.profiles.clone().iter().enumerate() {
            let dev_name = prof
                .devices
                .iter()
                .map(|t| {
                    devs.iter()
                        .find(|(id, _, _)| id.0 == t.device)
                        .map(|(_, n, _)| n.clone())
                        .unwrap_or_else(|| t.device.clone())
                })
                .collect::<Vec<_>>()
                .join("・");
            let recording = self.rec_profile == Some(i);
            let picking = self.auto_form.apply_pick == Some(i);
            let mut btns = div().flex().items_center().gap(px(8.));
            if recording {
                btns = btns.child(ui::chip("録画中", p.warn));
            }
            let help_txt = if recording {
                "録画中: 対象デバイスの画面で設定を変更すると自動で記録されます".to_string()
            } else {
                format!(
                    "{} 件の変更",
                    prof.devices.iter().map(|t| t.changes.len()).sum::<usize>()
                )
            };
            let row = ui::row_first(
                format!("{} ({dev_name})", prof.name).as_str(),
                Some(help_txt.as_str()),
                btns.child(ui::button(
                    format!("prof-apply-{i}"),
                    "適用",
                    Some("play"),
                    Btn::Glass,
                    cx,
                    move |this, _, cx| this.apply_profile(i, cx),
                ))
                .child(ui::button(
                    format!("prof-pick-{i}"),
                    if picking { "閉じる" } else { "選んで適用" },
                    Some("check"),
                    if picking { Btn::Glass } else { Btn::Ghost },
                    cx,
                    move |this, _, cx| {
                        if this.auto_form.apply_pick == Some(i) {
                            this.auto_form.apply_pick = None;
                        } else {
                            this.auto_form.apply_pick = Some(i);
                            // 既定は全デバイス選択。
                            let n = this
                                .prefs
                                .profiles
                                .get(i)
                                .map(|p| p.devices.len())
                                .unwrap_or(0);
                            this.auto_form.apply_sel = (0..n).collect();
                        }
                        cx.notify();
                    },
                ))
                .child(ui::button(
                    format!("prof-cap-{i}"),
                    "今の状態",
                    Some("save"),
                    Btn::Ghost,
                    cx,
                    move |this, _, cx| this.capture_profile(i, cx),
                ))
                .child(ui::button(
                    format!("prof-ren-{i}"),
                    "名前",
                    Some("pencil"),
                    Btn::Ghost,
                    cx,
                    move |this, w, cx| {
                        let Some(old) = this
                            .prefs
                            .profiles
                            .get(i)
                            .map(|p| p.name.clone())
                        else {
                            return;
                        };
                        let old_name = old.clone();
                        this.modal = Some(crate::app::Modal::Text {
                            title: "プロファイル名を変更".into(),
                            on_ok: Rc::new(move |this, v, _, cx| {
                                let v = v.trim().to_string();
                                if v.is_empty() || v == old {
                                    return;
                                }
                                if this.prefs.profiles.iter().any(|p| p.name == v) {
                                    this.toast("同名のプロファイルがあります", true, cx);
                                    return;
                                }
                                // ルールとデフォルトの参照も追従する (プロファイル名は一意)。
                                for r in this.prefs.app_rules.iter_mut() {
                                    if r.profile == old {
                                        r.profile = v.clone();
                                    }
                                }
                                if this.prefs.default_profile == old {
                                    this.prefs.default_profile = v.clone();
                                }
                                // 適用中の列も追従する (再適用を誘発しない)。
                                for a in this.proc_applied.iter_mut() {
                                    if let crate::procmon::AutoAction::Profile(n) = a {
                                        if *n == old {
                                            *n = v.clone();
                                        }
                                    }
                                }
                                if let Some(p) = this.prefs.profiles.get_mut(i) {
                                    p.name = v;
                                }
                                this.prefs.save();
                                cx.notify();
                            }),
                        });
                        // 現在値を入力欄へ (未作成なら現在値で作る)。
                        this.input("modal", &old_name, "", w, cx);
                        this.set_input("modal", &old_name, w, cx);
                        cx.notify();
                    },
                ))
                .child(ui::button(
                    format!("prof-rec-{i}"),
                    if recording { "停止" } else { "録画" },
                    Some("circle"),
                    if recording { Btn::Danger } else { Btn::Ghost },
                    cx,
                    move |this, _, cx| {
                        if this.rec_profile == Some(i) {
                            this.rec_profile = None;
                            let n = this
                                .prefs
                                .profiles
                                .get(i)
                                .map(|p| p.devices.iter().map(|t| t.changes.len()).sum::<usize>())
                                .unwrap_or(0);
                            this.toast(format!("録画終了: {n} 件を記録"), false, cx);
                        } else {
                            this.rec_profile = Some(i);
                            let name = this
                                .prefs
                                .profiles
                                .get(i)
                                .map(|p| p.name.clone())
                                .unwrap_or_default();
                            this.toast(
                                format!("録画開始: 「{name}」— デバイス画面での変更を記録します"),
                                false,
                                cx,
                            );
                        }
                        cx.notify();
                    },
                ))
                .child(ui::button(
                    format!("prof-del-{i}"),
                    "削除",
                    Some("trash-2"),
                    Btn::Ghost,
                    cx,
                    move |this, _, cx| {
                        this.prefs.profiles.remove(i);
                        if this.rec_profile == Some(i) {
                            this.rec_profile = None;
                        } else if let Some(r) = this.rec_profile {
                            if r > i {
                                this.rec_profile = Some(r - 1);
                            }
                        }
                        if this.auto_form.apply_pick == Some(i) {
                            this.auto_form.apply_pick = None;
                        } else if let Some(pk) = this.auto_form.apply_pick {
                            if pk > i {
                                this.auto_form.apply_pick = Some(pk - 1);
                            }
                        }
                        this.prefs.save();
                        cx.notify();
                    },
                )),
            );
            prof_body = prof_body.child(row);
            if picking {
                let target_names: Vec<String> = prof
                    .devices
                    .iter()
                    .map(|t| {
                        devs.iter()
                            .find(|(id, _, _)| id.0 == t.device)
                            .map(|(_, n, _)| n.clone())
                            .unwrap_or_else(|| t.device.clone())
                    })
                    .collect();
                let sel = self.auto_form.apply_sel.clone();
                prof_body = prof_body.child(ui::row(
                    "適用するデバイス",
                    Some("選んだデバイスの分だけ適用します"),
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(chips_row_multi(
                            "prof-pick-dev",
                            &target_names,
                            &sel,
                            cx,
                            Rc::new(|this, j, cx| {
                                let s = &mut this.auto_form.apply_sel;
                                if !s.remove(&j) {
                                    s.insert(j);
                                }
                                cx.notify();
                            }),
                        ))
                        .child(ui::button(
                            "prof-pick-apply",
                            "選択したデバイスに適用",
                            Some("play"),
                            Btn::Primary,
                            cx,
                            move |this, _, cx| {
                                let sel = this.auto_form.apply_sel.clone();
                                if sel.is_empty() {
                                    this.toast("適用するデバイスが選択されていません", true, cx);
                                    return;
                                }
                                this.apply_profile_sel(i, Some(&sel), cx);
                                this.auto_form.apply_pick = None;
                                cx.notify();
                            },
                        )),
                ));
            }
        }
        // 新規作成フォーム — 対象デバイスは複数選べ、全デバイスへまとめて
        // 適用するバンドルになる (録画は対象内の各デバイスの変更を振り分ける)。
        let dev_names: Vec<String> = devs.iter().map(|(_, n, _)| n.clone()).collect();
        let new_sel = self.auto_form.new_devs.clone();
        prof_body = prof_body.child(ui::row(
            "対象デバイス",
            Some("複数選べます — 全デバイスへまとめて適用します"),
            div().child(chips_row_multi(
                "prof-dev",
                &dev_names,
                &new_sel,
                cx,
                Rc::new(|this, i, cx| {
                    let s = &mut this.auto_form.new_devs;
                    if !s.remove(&i) {
                        s.insert(i);
                    }
                    cx.notify();
                }),
            )),
        ));
        let name_in = self.input(
            "auto-prof-name",
            "",
            "プロファイル名 (例: FPS / 動画編集)",
            window,
            cx,
        );
        prof_body = prof_body.child(ui::row_first(
            "新規プロファイル",
            Some("名前を付けて作成 → 録画で変更を集める"),
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .w(px(220.))
                        .child(gpui_kit::component::input::Input::new(&name_in)),
                )
                .child(ui::button(
                    "prof-new",
                    "作成",
                    Some("plus"),
                    Btn::Primary,
                    cx,
                    |this, w, cx| {
                        let name = this.input_value("auto-prof-name", cx).unwrap_or_default();
                        let name = name.trim().to_string();
                        if name.is_empty() {
                            this.toast("プロファイル名を入力してください", true, cx);
                            return;
                        }
                        if this.prefs.profiles.iter().any(|p| p.name == name) {
                            this.toast("同名のプロファイルがあります", true, cx);
                            return;
                        }
                        let devs = dev_list(this);
                        let targets: Vec<crate::prefs::ProfileTarget> = this
                            .auto_form
                            .new_devs
                            .iter()
                            .filter_map(|&i| devs.get(i))
                            .map(|(id, _, _)| crate::prefs::ProfileTarget {
                                device: id.0.clone(),
                                changes: vec![],
                            })
                            .collect();
                        if targets.is_empty() {
                            this.toast("対象デバイスを選んでください", true, cx);
                            return;
                        }
                        this.prefs.profiles.push(SavedProfile {
                            name,
                            devices: targets,
                        });
                        this.prefs.save();
                        this.set_input("auto-prof-name", "", w, cx);
                        this.auto_form.new_devs.clear();
                        cx.notify();
                    },
                )),
        ));
        page = page.child(ui::card_titled("設定プロファイル", "layers", None).child(prof_body));

        // ================= アプリ連動 =================
        let mut rule_body = ui::body().child(ui::row(
            "現在の前面アプリ",
            Some("登録したアプリが前面の間そのプロファイルを適用し、それ以外はデフォルトに戻します · exe 名の部分一致 · 複数一致は上から順に適用 (下が優先) · 前面が安定してから切替 (~2 秒)"),
            div().child(ui::chip(fg_now.clone(), p.accent)),
        ));
        // デフォルト: デバイスごとにプリセットを選ぶ (なし = そのデバイスは触らない)。
        let legacy_default = if self.prefs.default_presets.is_empty()
            && !self.prefs.default_profile.is_empty()
        {
            Some(self.prefs.default_profile.clone())
        } else {
            None
        };
        rule_body = rule_body.child(ui::row(
            "デフォルト",
            Some(if self.prefs.app_rules.is_empty() {
                "ルールが 1 件も無い間は適用されません。デバイスごとにプリセットを選べます"
            } else {
                "どのアプリにも一致しないときに、デバイスごとに選んだプリセットを適用します"
            }),
            div().child(ui::chip(
                if self.prefs.default_presets.is_empty() && legacy_default.is_none() {
                    "未設定"
                } else {
                    "設定済み"
                },
                p.faint,
            )),
        ));
        if let Some(legacy) = &legacy_default {
            rule_body = rule_body.child(ui::faint(format!(
                "旧形式のデフォルトプロファイル「{legacy}」が有効です。下でプリセットを選ぶと置き換わります。"
            )));
        }
        for (di, (did, dname, model)) in devs.iter().enumerate() {
            let current = self
                .prefs
                .default_presets
                .iter()
                .find(|x| x.device == did.0)
                .map(|x| x.preset.clone());
            let (labels, values, sel) = preset_items(model, current.as_deref());
            let has_presets = labels.len() > 1;
            let (did2, model2, values2) = (did.clone(), model.clone(), values.clone());
            rule_body = rule_body.child(ui::row(
                format!("デフォルト: {dname}").as_str(),
                Some(if has_presets {
                    "このデバイスのプリセットから選びます"
                } else {
                    "プリセットがまだありません (デバイス画面で保存できます)"
                }),
                div().child(chips_row(
                    &format!("default-preset-{di}"),
                    &labels,
                    sel,
                    cx,
                    Rc::new(move |this, i, cx| {
                        this.prefs.default_presets.retain(|x| x.device != did2.0);
                        if let Some(Some(name)) = values2.get(i) {
                            this.prefs.default_presets.push(crate::prefs::PresetRef {
                                device: did2.0.clone(),
                                model: model2.clone(),
                                preset: name.clone(),
                            });
                        }
                        // プリセット形式へ移行したら旧プロファイル参照は消す。
                        this.prefs.default_profile.clear();
                        this.prefs.save();
                        cx.notify();
                    }),
                )),
            ));
        }
        if self.prefs.app_rules.is_empty() {
            rule_body = rule_body.child(ui::faint(
                "ルールはまだありません。ゲーム等の exe 名とデバイスごとのプリセットを登録すると、そのアプリが前面の間だけ自動適用し、離れるとデフォルトに戻ります。",
            ));
        }
        for (i, rule) in self.prefs.app_rules.clone().iter().enumerate() {
            let active = self.app_rule_active(i, &fg_now);
            let pat = rule.process.trim().to_lowercase();
            let is_running = !pat.is_empty() && running_set.iter().any(|e| e.contains(&pat));
            let editing = self.auto_form.edit_rule == Some(i);
            let prof_name = if !rule.presets.is_empty() {
                rule.presets
                    .iter()
                    .map(|x| {
                        let dn = devs
                            .iter()
                            .find(|(id, _, _)| id.0 == x.device)
                            .map(|(_, n, _)| n.clone())
                            .unwrap_or_else(|| x.device.clone());
                        format!("{dn}: {}", x.preset)
                    })
                    .collect::<Vec<_>>()
                    .join(" / ")
            } else if !rule.profile.is_empty() {
                format!("プロファイル「{}」(旧形式)", rule.profile)
            } else {
                "(未設定)".to_string()
            };
            rule_body = rule_body.child(ui::row_first(
                format!("{} → {}", rule.process, prof_name).as_str(),
                Some("このアプリが前面の間適用します"),
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(if active {
                        ui::chip("適用中", p.ok)
                    } else if !rule.enabled {
                        ui::chip("無効", p.faint)
                    } else if is_running {
                        ui::chip("実行中", p.accent)
                    } else {
                        ui::chip("待機", p.faint)
                    })
                    .child(ui::toggle(
                        format!("rule-en-{i}"),
                        rule.enabled,
                        cx,
                        move |this, v, cx| {
                            if let Some(r) = this.prefs.app_rules.get_mut(i) {
                                r.enabled = v;
                            }
                            this.prefs.save();
                            cx.notify();
                        },
                    ))
                    .child(ui::button(
                        format!("rule-edit-{i}"),
                        if editing { "閉じる" } else { "編集" },
                        Some("pencil"),
                        if editing { Btn::Glass } else { Btn::Ghost },
                        cx,
                        move |this, w, cx| {
                            if this.auto_form.edit_rule == Some(i) {
                                this.auto_form.edit_rule = None;
                                this.auto_form.rule_presets.clear();
                                this.set_input("auto-proc-name", "", w, cx);
                                cx.notify();
                                return;
                            }
                            let Some(rule) = this.prefs.app_rules.get(i).cloned() else {
                                return;
                            };
                            this.auto_form.rule_presets = rule
                                .presets
                                .iter()
                                .map(|x| (x.device.clone(), x.preset.clone()))
                                .collect();
                            this.input("auto-proc-name", &rule.process, "", w, cx);
                            this.set_input("auto-proc-name", &rule.process, w, cx);
                            this.auto_form.edit_rule = Some(i);
                            cx.notify();
                        },
                    ))
                    .child(ui::button(
                        format!("rule-del-{i}"),
                        "削除",
                        Some("trash-2"),
                        Btn::Ghost,
                        cx,
                        move |this, _, cx| {
                            this.prefs.app_rules.remove(i);
                            if this.auto_form.edit_rule == Some(i) {
                                this.auto_form.edit_rule = None;
                            } else if let Some(e) = this.auto_form.edit_rule {
                                if e > i {
                                    this.auto_form.edit_rule = Some(e - 1);
                                }
                            }
                            this.prefs.save();
                            cx.notify();
                        },
                    )),
            ));
        }
        // ルール追加フォーム (デバイスごとにプリセットを選ぶ)。
        let proc_in = self.input(
            "auto-proc-name",
            "",
            "exe 名 (例: valorant-win64-shipping / 部分一致可)",
            window,
            cx,
        );
        // 実行中のアプリ一覧 → ドロップダウンで選ぶと入力欄へ入る。
        let proc_items: Vec<crate::app::PopItem> = running
            .iter()
            .map(|(exe, title)| {
                let mut it = crate::app::PopItem::new(exe.clone(), false);
                if !title.is_empty() {
                    it.sub = Some(title.clone());
                }
                it.icon = Some("app-window");
                it
            })
            .collect();
        let editing = self.auto_form.edit_rule;
        let exe_list: Vec<String> = running.iter().map(|(e, _)| e.clone()).collect();
        rule_body = rule_body
            .child(ui::row(
                "アプリ",
                Some("実行中のアプリから選ぶか、exe 名を直接入力 (部分一致)"),
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .w(px(260.))
                            .child(gpui_kit::component::input::Input::new(&proc_in)),
                    )
                    .child(ui::select(
                        "auto-proc-pick",
                        proc_items,
                        "実行中のアプリ…",
                        220.,
                        cx,
                        move |this, i, w, cx| {
                            if let Some(exe) = exe_list.get(i).cloned() {
                                this.set_input("auto-proc-name", &exe, w, cx);
                            }
                        },
                    ))
                    .child(ui::button(
                        "proc-capture",
                        "前面を取得",
                        Some("scan"),
                        Btn::Ghost,
                        cx,
                        move |this, w, cx| {
                            if let Some(exe) = procmon::foreground_app() {
                                this.set_input("auto-proc-name", &exe, w, cx);
                            } else {
                                this.toast("前面アプリを取得できません", true, cx);
                            }
                        },
                    )),
            ))
            ;
        for (di, (did, dname, model)) in devs.iter().enumerate() {
            let current = self.auto_form.rule_presets.get(&did.0).cloned();
            let (labels, values, sel) = preset_items(model, current.as_deref());
            let has_presets = labels.len() > 1;
            let (did2, values2) = (did.clone(), values.clone());
            rule_body = rule_body.child(ui::row(
                format!("前面の間: {dname}").as_str(),
                Some(if has_presets {
                    "このデバイスのプリセットから選びます (なし = 触らない)"
                } else {
                    "プリセットがまだありません (デバイス画面で保存できます)"
                }),
                div().child(chips_row(
                    &format!("rule-preset-{di}"),
                    &labels,
                    sel,
                    cx,
                    Rc::new(move |this, i, cx| {
                        match values2.get(i) {
                            Some(Some(name)) => {
                                this.auto_form
                                    .rule_presets
                                    .insert(did2.0.clone(), name.clone());
                            }
                            _ => {
                                this.auto_form.rule_presets.remove(&did2.0);
                            }
                        }
                        cx.notify();
                    }),
                )),
            ));
        }
        rule_body = rule_body.child(ui::row_first(
                if editing.is_some() {
                    "ルールを更新"
                } else {
                    "ルールを追加"
                },
                Some(if editing.is_some() {
                    "フォームの内容で上書きします"
                } else {
                    "約1秒ごとに前面アプリを確認します (最小化中も動作)"
                }),
                {
                    let commit = Rc::new(
                        |this: &mut Shell, w: &mut Window, cx: &mut Context<Shell>| {
                            let proc = this.input_value("auto-proc-name", cx).unwrap_or_default();
                            let proc = proc.trim().to_lowercase();
                            if proc.is_empty() {
                                this.toast("アプリ名を入力してください", true, cx);
                                return;
                            }
                            // フォームの選択を PresetRef 列へ (デバイスの機種を添える)。
                            let devs = dev_list(this);
                            let presets: Vec<crate::prefs::PresetRef> = this
                                .auto_form
                                .rule_presets
                                .iter()
                                .filter_map(|(did, name)| {
                                    devs.iter()
                                        .find(|(id, _, _)| &id.0 == did)
                                        .map(|(_, _, model)| crate::prefs::PresetRef {
                                            device: did.clone(),
                                            model: model.clone(),
                                            preset: name.clone(),
                                        })
                                })
                                .collect();
                            if presets.is_empty() {
                                this.toast(
                                    "デバイスのプリセットを 1 つ以上選んでください",
                                    true,
                                    cx,
                                );
                                return;
                            }
                            if let Some(ei) = this.auto_form.edit_rule {
                                if let Some(r) = this.prefs.app_rules.get_mut(ei) {
                                    r.process = proc;
                                    r.presets = presets;
                                    // 編集したら旧プロファイル形式からは移行する。
                                    r.profile.clear();
                                }
                                this.auto_form.edit_rule = None;
                            } else {
                                this.prefs.app_rules.push(crate::prefs::AppRule {
                                    process: proc,
                                    presets,
                                    profile: String::new(),
                                    enabled: true,
                                });
                            }
                            this.auto_form.rule_presets.clear();
                            this.prefs.save();
                            this.set_input("auto-proc-name", "", w, cx);
                            cx.notify();
                        },
                    );
                    let mut b = div().flex().items_center().gap(px(8.)).child(ui::button(
                        if editing.is_some() {
                            "rule-update"
                        } else {
                            "rule-add"
                        },
                        if editing.is_some() {
                            "更新"
                        } else {
                            "追加"
                        },
                        Some(if editing.is_some() { "check" } else { "plus" }),
                        Btn::Primary,
                        cx,
                        move |this, w, cx| commit(this, w, cx),
                    ));
                    if editing.is_some() {
                        b = b.child(ui::button(
                            "rule-cancel",
                            "キャンセル",
                            None,
                            Btn::Ghost,
                            cx,
                            |this, w, cx| {
                                this.auto_form.edit_rule = None;
                                this.auto_form.rule_presets.clear();
                                this.set_input("auto-proc-name", "", w, cx);
                                cx.notify();
                            },
                        ));
                    }
                    b
                },
            ));
        let pending_n: usize = self.proc_pending.iter().map(|(_, q)| q.len()).sum::<usize>()
            + self.proc_pending_presets.len();
        let proc_trailing = (pending_n > 0)
            .then(|| ui::chip(format!("保留 {pending_n} 件"), p.warn).into_any_element());
        page = page.child(ui::card_titled("アプリ連動", "monitor", proc_trailing).child(rule_body));

        div()
            .id("auto-scroll")
            .size_full()
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(theme::PAGE_GAP))
                    .p(px(theme::PAGE_PAD))
                    .pt(px(theme::PAGE_TOP))
                    .pb(px(theme::PAGE_BOT))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .child(ui::title("自動化"))
                            .child(ui::sub(
                                "アプリ連動は、登録したアプリが前面にある間、デバイスごとに選んだプリセットを適用し、それ以外はデフォルトのプリセットに戻します。プリセットは各デバイス画面で保存できます。",
                            )),
                    )
                    .child(page),
            )
    }
}
