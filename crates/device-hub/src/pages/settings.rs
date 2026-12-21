//! アプリ設定 (見た目・動作・バックエンド)。

use crate::app::{PopItem, Shell};
use crate::theme;
use crate::ui::{self, Btn};
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::sync::Arc;

impl Shell {
    pub fn page_settings(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = theme::pal();
        let light = theme::is_light();

        let mut accents = div().flex().gap(px(10.));
        for (i, (name, hx)) in theme::ACCENTS.iter().enumerate() {
            let on = theme::accent_index() as usize == i;
            accents = accents.child(
                div()
                    .id(SharedString::from(format!("accent-{i}")))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(4.))
                    .cursor_pointer()
                    .child(ui::swatch(theme::hex(*hx, 1.), 28., on))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(if on { p.fg } else { p.faint })
                            .child(*name),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        theme::set_accent(i as u8);
                        this.prefs.accent = i as u8;
                        this.prefs.save();
                        cx.notify();
                    })),
            );
        }

        let wall = self.prefs.wallpaper.clone();
        let look = ui::card_titled("見た目", "palette", None).child(
            ui::body()
                .pb(px(12.))
                .child(ui::row_first(
                    "テーマ",
                    None,
                    ui::segmented(
                        "theme",
                        &["ダーク".into(), "ライト".into()],
                        light as usize,
                        cx,
                        |this, i, cx| this.set_light(i == 1, cx),
                    )
                    .w(px(200.)),
                ))
                .child(ui::row("アクセントカラー", None, accents))
                .child(ui::row(
                    "フォント",
                    Some("Geist / IBM Plex Sans JP / Zen Maru Gothic は同梱。他は未インストール時にフォールバック"),
                    ui::select(
                        "font",
                        theme::FONT_OPTIONS
                            .iter()
                            .enumerate()
                            .map(|(i, o)| PopItem::new(o.1, i == theme::font_index()))
                            .collect(),
                        theme::FONT_OPTIONS[theme::font_index()].1,
                        300.,
                        cx,
                        |this, i, _w, cx| {
                            let id = theme::FONT_OPTIONS[i].0;
                            theme::set_font_id(id);
                            // Zen Maru 系を初めて選んだときここで登録する。
                            theme::install_fonts(cx);
                            this.prefs.font = id.into();
                            this.prefs.save();
                            cx.notify();
                        },
                    ),
                ))
                .child(
                    div().px(px(14.)).pb(px(12.)).child(
                        div()
                            .font(theme::ui_font())
                            .text_size(px(14.))
                            .text_color(p.sub)
                            .child("プレビュー: あいうえお ABC 1600 DPI / 8KHz"),
                    ),
                )
                .child(ui::row(
                    "Liquid Glass",
                    Some("オフにすると不透明な面になり、GPU 負荷がさらに下がります"),
                    ui::toggle("glass", theme::glass_on(), cx, |this, on, cx| {
                        theme::set_glass(on);
                        this.prefs.glass = on;
                        this.prefs.save();
                        cx.notify();
                    }),
                ))
                .child(ui::row(
                    "アニメーション",
                    None,
                    ui::toggle("motion", theme::motion_on(), cx, |this, on, cx| {
                        theme::set_motion(on);
                        this.prefs.motion = on;
                        this.prefs.save();
                        cx.notify();
                    }),
                ))
                .child(ui::row(
                    "壁紙",
                    Some(match &wall {
                        Some(w) => w.as_str(),
                        None => "オーロラ (自動生成)",
                    }),
                    div()
                        .flex()
                        .gap(px(6.))
                        .child(ui::button(
                            "wall-pick",
                            "画像を選ぶ",
                            Some("image"),
                            Btn::Glass,
                            cx,
                            |this, _, cx| {
                                if let Some(f) = rfd::FileDialog::new()
                                    .add_filter("画像", &["png", "jpg", "jpeg"])
                                    .pick_file()
                                {
                                    this.prefs.wallpaper = Some(f.display().to_string());
                                    this.prefs.save();
                                    cx.notify();
                                }
                            },
                        ))
                        .when(wall.is_some(), |d| {
                            d.child(ui::button(
                                "wall-reset",
                                "既定",
                                None,
                                Btn::Ghost,
                                cx,
                                |this, _, cx| {
                                    this.prefs.wallpaper = None;
                                    this.prefs.save();
                                    cx.notify();
                                },
                            ))
                        }),
                )),
        );

        let demo = self.hub.demo;
        let backend = ui::card_titled("デバイス接続", "usb", None).child(
            ui::body()
                .pb(px(12.))
                .child(ui::row_first(
                    "モード",
                    Some(if demo {
                        "デモデバイスを表示中 (実機には書き込みません)"
                    } else {
                        "接続された実機を使用中"
                    }),
                    ui::segmented(
                        "backend",
                        &["実機".into(), "デモ".into()],
                        demo as usize,
                        cx,
                        |this, i, cx| {
                            if i == 1 {
                                this.hub
                                    .switch_backend(Arc::new(devhub_core::demo::DemoHub::new()));
                            } else {
                                match devhub_hid::connect() {
                                    Ok(b) => this.hub.switch_backend(b),
                                    Err(e) => {
                                        this.toast(format!("HID を開けません: {e}"), true, cx)
                                    }
                                }
                            }
                            this.route = crate::app::Route::Settings;
                            cx.notify();
                        },
                    )
                    .w(px(200.)),
                ))
                .child(ui::row(
                    "再検索",
                    Some("2 秒ごとに自動で検索しています"),
                    ui::button(
                        "rescan2",
                        "今すぐ検索",
                        Some("refresh-cw"),
                        Btn::Glass,
                        cx,
                        |this, _, cx| {
                            this.hub.scan();
                            cx.notify();
                        },
                    ),
                )),
        );

        let fw = ui::card_titled("ファームウェア更新", "download", None).child(
            ui::body()
                .pb(px(12.))
                .child(ui::row_first(
                    "更新を確認する",
                    Some(
                        "起動時に公式の配布元を確認します (24 時間に 1 回まで・書き込みはしません)",
                    ),
                    ui::toggle("fw-check", self.prefs.fw_check, cx, |this, on, cx| {
                        this.prefs.fw_check = on;
                        this.prefs.save();
                        this.hub.fw_enabled = on;
                        cx.notify();
                    }),
                ))
                .child(ui::row(
                    "Windows 通知にも出す",
                    Some("新しいファームウェアが見つかったら通知センターにも表示"),
                    ui::toggle(
                        "fw-native",
                        self.prefs.fw_native_notify,
                        cx,
                        |this, on, cx| {
                            this.prefs.fw_native_notify = on;
                            this.prefs.save();
                            this.hub.fw_native = on;
                            cx.notify();
                        },
                    ),
                ))
                .child(ui::row(
                    "今すぐ確認",
                    Some("接続中のデバイス全部を確認します"),
                    ui::button(
                        "fw-now",
                        "確認",
                        Some("refresh-cw"),
                        Btn::Glass,
                        cx,
                        |this, _, cx| {
                            let n = this.hub.check_all_firmware(true);
                            let msg = if n == 0 {
                                "確認できるデバイスがありません (対応デバイスを開いてください)"
                                    .to_string()
                            } else {
                                format!("{n} 台のファームウェアを確認しています…")
                            };
                            this.toast(msg, false, cx);
                        },
                    ),
                )),
        );

        let startup = ui::card_titled("起動", "power", None).child(
            ui::body()
                .pb(px(12.))
                .child(ui::row_first(
                    "Windows 起動時に自動起動",
                    Some("サインインすると自動で起動します (レジストリの Run キーに登録)"),
                    ui::toggle("autostart", self.prefs.autostart, cx, |this, on, cx| {
                        match crate::autostart::set_enabled(on) {
                            Ok(()) => {
                                this.prefs.autostart = on;
                                this.prefs.save();
                                this.sync_tray(cx);
                            }
                            Err(e) => this.toast(
                                format!("自動起動の設定に失敗しました: {e}"),
                                true,
                                cx,
                            ),
                        }
                        cx.notify();
                    }),
                ))
                .child(ui::row(
                    "起動時はタスクトレイに格納",
                    Some("ウィンドウを出さず、タスクトレイのアイコンから開きます"),
                    ui::toggle(
                        "start-in-tray",
                        self.prefs.start_in_tray,
                        cx,
                        |this, on, cx| {
                            this.prefs.start_in_tray = on;
                            this.prefs.save();
                            this.sync_tray(cx);
                            cx.notify();
                        },
                    ),
                ))
                .child(ui::row(
                    "最小化でタスクトレイに格納",
                    Some("最小化したときにタスクバーではなくトレイへ入れます"),
                    ui::toggle(
                        "minimize-to-tray",
                        self.prefs.minimize_to_tray,
                        cx,
                        |this, on, cx| {
                            this.prefs.minimize_to_tray = on;
                            this.prefs.save();
                            this.sync_tray(cx);
                            cx.notify();
                        },
                    ),
                ))
                .child(ui::row(
                    "閉じるボタンでタスクトレイに格納",
                    Some("× を押しても終了せずトレイへ入れます (終了はトレイのメニューから)"),
                    ui::toggle(
                        "close-to-tray",
                        self.prefs.close_to_tray,
                        cx,
                        |this, on, cx| {
                            this.prefs.close_to_tray = on;
                            this.prefs.save();
                            this.sync_tray(cx);
                            cx.notify();
                        },
                    ),
                ))
                .child(ui::row(
                    "トレイに電池残量を表示",
                    Some("各デバイスと Xbox コントローラーの電池残量をツールチップとメニューに表示します"),
                    ui::toggle(
                        "battery-tray",
                        self.prefs.battery_tray,
                        cx,
                        |this, on, cx| {
                            this.prefs.battery_tray = on;
                            this.prefs.save();
                            this.sync_tray(cx);
                            cx.notify();
                        },
                    ),
                ))
                .child(ui::row(
                    "起動時に前回の状態を復元",
                    Some("デバイスごとの前回の設定を覚えておき、起動時に自動で戻します"),
                    ui::toggle(
                        "restore-last-state",
                        self.prefs.restore_last_state,
                        cx,
                        |this, on, cx| {
                            this.prefs.restore_last_state = on;
                            this.prefs.save();
                            this.hub.restore_last = on;
                            cx.notify();
                        },
                    ),
                ))
                .child(ui::row(
                    "マウスの接続先切替にキーボードを連動",
                    Some("マウスの Easy-Switch ボタンで接続先を切り替えると、同じ番号の接続先へキーボードも切り替えます (キーボード側でその接続先がペアリング済みのときのみ。既定 ON。切替通知を出さない機種では、マウスの消失から推測します)"),
                    ui::toggle(
                        "host-follow",
                        self.prefs.host_follow_on(),
                        cx,
                        |this, on, cx| {
                            this.prefs.host_follow_v2 = Some(on);
                            this.prefs.host_follow = on;
                            this.prefs.save();
                            this.hub.host_follow = on;
                            cx.notify();
                        },
                    ),
                )),
        );


        // 電池残量の表示設定 (ストリップ / 個別アイコン / なし)。
        let display_idx = match crate::tray::DisplayMode::from_pref(&self.prefs.battery_display) {
            crate::tray::DisplayMode::Strip => 0,
            crate::tray::DisplayMode::Icons => 1,
            crate::tray::DisplayMode::None => 2,
        };
        let mut battery_icons_body = ui::body()
            .pb(px(12.))
            .child(ui::row_first(
                "表示方式",
                Some("ストリップはタスクバーの時計の左に「絵柄 残量％」を横並びで出します"),
                ui::segmented(
                    "battery-display",
                    &["ストリップ".into(), "トレイアイコン".into(), "なし".into()],
                    display_idx,
                    cx,
                    |this, i, cx| {
                        this.prefs.battery_display = match i {
                            1 => "icons",
                            2 => "none",
                            _ => "strip",
                        }
                        .into();
                        this.prefs.save();
                        this.sync_tray(cx);
                    },
                )
                .w(px(280.)),
            ))
            .child(ui::row(
                "ピル背景",
                Some("ストリップでデバイスごとにカプセル型の背景を付けます"),
                ui::toggle(
                    "battery-strip-pill",
                    self.prefs.battery_strip_pill,
                    cx,
                    |this, on, cx| {
                        this.prefs.battery_strip_pill = on;
                        this.prefs.save();
                        this.sync_tray(cx);
                        cx.notify();
                    },
                ),
            ))
            .child(ui::row(
                "デバイスごとに残量を表示",
                Some("接続中のデバイスごとに種類の絵柄と残量％を表示します"),
                ui::toggle(
                    "battery-icons",
                    self.prefs.battery_icons,
                    cx,
                    |this, on, cx| {
                        this.prefs.battery_icons = on;
                        this.prefs.save();
                        this.sync_tray(cx);
                        cx.notify();
                    },
                ),
            ));
        let mut icon_devices: Vec<(String, String)> = Vec::new();
        for d in &self.hub.devices {
            if d.battery.is_some_and(|b| b.percent.is_some()) {
                let name = self
                    .prefs
                    .nicknames
                    .get(&d.id.0)
                    .cloned()
                    .unwrap_or_else(|| d.name.clone());
                icon_devices.push((d.id.0.clone(), name));
            }
        }
        for x in &self.xbox {
            icon_devices.push((format!("xbox:{}", x.id), x.name.clone()));
        }
        if icon_devices.is_empty() {
            battery_icons_body = battery_icons_body.child(ui::row(
                "接続中のデバイス",
                Some("残量が取れるデバイスが接続されると、ここに個別の表示切替が出ます"),
                ui::faint("なし"),
            ));
        }
        for (key, name) in icon_devices {
            let shown = !self.prefs.battery_icon_hidden.contains(&key);
            let toggle_key = key.clone();
            battery_icons_body = battery_icons_body.child(ui::row(
                &format!("{name} を表示"),
                None,
                ui::toggle(
                    SharedString::from(format!("battery-icon-{key}")),
                    shown,
                    cx,
                    move |this, on, cx| {
                        if on {
                            this.prefs.battery_icon_hidden.retain(|k| k != &toggle_key);
                        } else if !this.prefs.battery_icon_hidden.contains(&toggle_key) {
                            this.prefs.battery_icon_hidden.push(toggle_key.clone());
                        }
                        this.prefs.save();
                        this.sync_tray(cx);
                        cx.notify();
                    },
                ),
            ));
        }
        let battery_icons_card =
            ui::card_titled("電池残量の表示", "battery-full", None).child(battery_icons_body);

        let upd_state = self.update_phase.clone();
        let upd_status = match &upd_state {
            crate::updater::UpdatePhase::Idle => {
                "起動時に新しいバージョンを確認します".to_string()
            }
            crate::updater::UpdatePhase::Checking => "確認中…".to_string(),
            crate::updater::UpdatePhase::Newer(info) => {
                format!("新しいバージョン v{} が利用可能です", info.version)
            }
            crate::updater::UpdatePhase::UpToDate(v) => format!("最新版です (v{v})"),
            crate::updater::UpdatePhase::Error(e) => format!("確認に失敗しました: {e}"),
            crate::updater::UpdatePhase::Downloading(info) => {
                format!("v{} をダウンロード中…", info.version)
            }
            crate::updater::UpdatePhase::Installing(info) => {
                format!("v{} を適用中…", info.version)
            }
        };
        let upd_busy = upd_state.busy();
        let mut upd_actions = div().flex().gap(px(6.));
        upd_actions = upd_actions.child(ui::button(
            "update-check",
            "更新を確認",
            Some("refresh-cw"),
            Btn::Glass,
            cx,
            move |this, _, cx| {
                if !upd_busy {
                    this.check_update(true, cx);
                }
            },
        ));
        if let crate::updater::UpdatePhase::Newer(_) = &upd_state {
            upd_actions = upd_actions.child(ui::button(
                "update-install",
                "更新する",
                Some("download"),
                Btn::Primary,
                cx,
                |this, _, cx| {
                    this.install_update(cx);
                },
            ));
        }
        let update = ui::card_titled("アプリの更新", "refresh-cw", None).child(
            ui::body()
                .pb(px(12.))
                .child(ui::row_first(
                    &format!("現在のバージョン v{}", crate::updater::CURRENT_VERSION),
                    Some(&upd_status),
                    upd_actions,
                ))
                .child(ui::row(
                    "起動時に更新を確認",
                    Some("新しいバージョンがあるときだけ静かに通知します"),
                    ui::toggle(
                        "auto-update-check",
                        self.prefs.auto_update_check,
                        cx,
                        |this, on, cx| {
                            this.prefs.auto_update_check = on;
                            this.prefs.save();
                            cx.notify();
                        },
                    ),
                ))
                .child(ui::row(
                    "仕組み",
                    Some("GitHub Releases から取得し、minisign 署名を検証してから実行ファイルを置き換えて再起動します。OBS プラグインは手動で更新してください"),
                    ui::faint("署名検証あり"),
                )),
        );

        let about = ui::card_titled("このアプリについて", "info", None).child(
            ui::body()
                .pb(px(14.))
                .gap(px(6.))
                .pt(px(4.))
                .child(ui::sub(format!("Device Hub {}", env!("CARGO_PKG_VERSION"))))
                .child(ui::faint("mouse.fit / hub.xsyd.top の設定をブラウザなしで行うための個人用ツール。GPUI + Liquid Glass。"))
                .child(ui::faint("新しいデバイスの追加方法: docs/ADD_DEVICE.md")),
        );

        div()
            .id("settings-scroll")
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
                    .child(ui::title("アプリ設定"))
                    .child(ui::grid2({
                        let mut cards = vec![
                            look.into_any_element(),
                            backend.into_any_element(),
                        ];
                        // 起動まわりは Windows 専用 (レジストリ/トレイ)。
                        if cfg!(windows) {
                            cards.push(startup.into_any_element());
                            cards.push(battery_icons_card.into_any_element());
                        }
                        cards.push(fw.into_any_element());
                        cards.push(update.into_any_element());
                        cards.push(about.into_any_element());
                        cards
                    })),
            )
    }
}
