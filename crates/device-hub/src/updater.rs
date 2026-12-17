//! アプリ本体の自動更新 (UI とバックグラウンド処理の配線)。
//!
//! 実際の HTTP・署名検証・実行ファイル置き換えは `devhub_update::selfupdate`。
//! ここでは UI スレッドを止めないよう別スレッドで実行し、結果を
//! `UpdateMsg` として Shell に戻す。

use crate::app::Shell;
use devhub_update::selfupdate::{CheckResult, ReleaseInfo};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender};
use gpui_kit::prelude::*;
use gpui_kit::*;

/// 表示しているアプリのバージョン (Cargo.toml の version)。
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 更新チェック / ダウンロード / 適用の進捗。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdatePhase {
    Idle,
    Checking,
    /// 新しい版が見つかった (設定の「更新する」で適用)。
    Newer(ReleaseInfo),
    UpToDate(String),
    Error(String),
    Downloading(ReleaseInfo),
    Installing(ReleaseInfo),
}

impl UpdatePhase {
    pub fn busy(&self) -> bool {
        matches!(
            self,
            UpdatePhase::Checking | UpdatePhase::Downloading(_) | UpdatePhase::Installing(_)
        )
    }
}

/// バックグラウンド処理 → UI。
pub enum UpdateMsg {
    Checked(Result<CheckResult, String>, bool),
    Downloaded(Result<Vec<u8>, String>, ReleaseInfo),
    Applied(Result<(), String>),
}

pub fn channel() -> (UnboundedSender<UpdateMsg>, UnboundedReceiver<UpdateMsg>) {
    futures::channel::mpsc::unbounded()
}

impl Shell {
    /// GitHub Releases の最新版を確認する。`manual` のときは結果 (最新・失敗) も
    /// トーストで報告する。起動時の自動確認は新しい版があるときだけ通知する。
    pub fn check_update(&mut self, manual: bool, cx: &mut Context<Self>) {
        if self.update_phase.busy() {
            if manual {
                self.toast("更新を確認しています…", false, cx);
            }
            return;
        }
        self.update_phase = UpdatePhase::Checking;
        if manual {
            cx.notify();
        }
        let tx = self.upd_tx.clone();
        std::thread::spawn(move || {
            let res = devhub_update::selfupdate::check_latest(CURRENT_VERSION).map_err(|e| e.0);
            let _ = tx.unbounded_send(UpdateMsg::Checked(res, manual));
        });
    }

    /// 見つかった新しい版をダウンロード・検証して適用する。
    pub fn install_update(&mut self, cx: &mut Context<Self>) {
        let UpdatePhase::Newer(info) = self.update_phase.clone() else {
            return;
        };
        self.update_phase = UpdatePhase::Downloading(info.clone());
        cx.notify();
        let tx = self.upd_tx.clone();
        std::thread::spawn(move || {
            let res = devhub_update::selfupdate::download_and_verify(&info).map_err(|e| e.0);
            let _ = tx.unbounded_send(UpdateMsg::Downloaded(res, info));
        });
    }

    pub fn on_update_msg(&mut self, msg: UpdateMsg, cx: &mut Context<Self>) {
        match msg {
            UpdateMsg::Checked(res, manual) => match res {
                Ok(CheckResult::UpToDate { latest }) => {
                    self.update_phase = UpdatePhase::UpToDate(latest);
                    if manual {
                        self.toast(
                            format!("最新版です (v{CURRENT_VERSION})"),
                            false,
                            cx,
                        );
                    }
                }
                Ok(CheckResult::Newer(info)) => {
                    let v = info.version.clone();
                    self.update_phase = UpdatePhase::Newer(info);
                    self.toast(
                        format!(
                            "新しいバージョン v{v} があります (設定 › このアプリについて から更新できます)"
                        ),
                        false,
                        cx,
                    );
                }
                Err(e) => {
                    self.update_phase = UpdatePhase::Error(e.clone());
                    if manual {
                        self.toast(format!("更新の確認に失敗しました: {e}"), true, cx);
                    }
                }
            },
            UpdateMsg::Downloaded(res, info) => match res {
                Ok(data) => {
                    self.update_phase = UpdatePhase::Installing(info);
                    cx.notify();
                    let tx = self.upd_tx.clone();
                    std::thread::spawn(move || {
                        let res = devhub_update::selfupdate::apply_update(&data);
                        let _ = tx.unbounded_send(UpdateMsg::Applied(res));
                    });
                }
                Err(e) => {
                    self.update_phase = UpdatePhase::Error(e.clone());
                    self.toast(format!("更新のダウンロードに失敗しました: {e}"), true, cx);
                }
            },
            UpdateMsg::Applied(res) => match res {
                Ok(()) => {
                    // 新しいプロセスは起動済み。こちらは終了する。
                    self.toast("更新を適用しました。再起動します…", false, cx);
                    self.tray = None;
                    cx.quit();
                }
                Err(e) => {
                    self.update_phase = UpdatePhase::Error(e.clone());
                    self.toast(format!("更新の適用に失敗しました: {e}"), true, cx);
                }
            },
        }
        cx.notify();
    }
}
