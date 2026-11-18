# device-hub Logicool (HID++) 対応 設計書

作成: 2026-11-19 / 対象: ERGO K860・MX Ergo を Logi Options+ なしで設定できるようにする
土台: [pity-zxcv/device-hub](https://github.com/pity-zxcv/device-hub) v0.3.0 をプライベートに複製して改修

---

## 0. 進捗 (2026-11-19 朝時点)

- プライベート複製リポジトリ **TobuHituzi/device-hub-logi** 作成済み (GitHub インポート、全36コミット)
- **Phase 0 完了**: `DriverKind::Hidpp` 追加 (契約は追加のみ)、registry に Unifying (046D:C52B) / Bolt (046D:C548) を登録、システム画面のドライバ名表示に対応
- **Phase 1–2 実装済み**: `crates/devhub-hid/src/hidpp.rs` — HID++ トランスポート (送受信・エラー処理・通知スキップ)、フィーチャー発見、電池・機種名・種別・FW 読み取り、K860 の Fn 切替 (0x40A3/0x40A0)、MX Ergo のポインタ速度 (0x2205)。scan はレシーバー配下を裏スレッドでプローブし、スロットごとに個別デバイスとして出す
- 診断用 `examples/logiprobe.rs` を追加 (実機でフィーチャー表を採取するため)
- 検証: `cargo check` (devhub-core / devhub-hid) 通過、`cargo test` 53 件全通過 (HID++ のモック往復テスト 6 件を含む)。**実機検証はまだ** — ご主人様の Windows で logiprobe を回すところから

## 1. 結論サマリ

- Logicool の設定プロトコルは **HID++ 2.0**。仕様は公開情報が揃っており、ゼロからの解析は不要。
- device-hub は「契約 v2」(`HubBackend` / `DeviceDriver` トレイト + `Capabilities` 宣言) で
  ドライバ差し替え式に設計されており、**UI は caps を返せば自動で画面が出る**。
  HID++ ドライバを 1 本足すのが正攻法で、フロントエンド改修は最小限で済む。
- 置換スコープは Options+ の日常設定に絞る: 電池表示 / Fn 切替 / ポインタ速度 / ボタン・キー割り当て。
  Flow・ファームウェア更新・クラウド同期は対象外。

## 2. 本家の構造 (2026-11-19 時点のソースで確認)

| 部品 | 役割 | HID++ 対応での扱い |
|---|---|---|
| `crates/devhub-core` | 契約 v2: `model` (Capabilities/DeviceState/Change)、`backend` トレイト、`registry` (既知デバイス表)、`demo` バックエンド | `DriverKind::Hidpp` を追加、registry に行追加 |
| `crates/devhub-hid` | 実機ドライバ: `transport.rs` (hidapi の薄い層 + テスト用 Mock)、`mousefit8.rs` / `xsyd.rs` / `atk.rs` / `lamzu.rs` | `hidpp.rs` を新規追加。transport の Channel/Mock は再利用可能 |
| `crates/device-hub` | GPUI フロントエンド。caps 駆動で画面が決まる | 原則変更不要。汎用 `SettingSpec` で大半を賄う |
| `docs/ADD_DEVICE.md` | デバイス追加手順 (識別→解析→登録→ドライバ→fixtures→実機検証) | この手順にそのまま乗る |

ドライバ契約 (`DeviceDriver`): `info()` / `caps()` / 状態の読み取り / `apply(Change)` / アクション。
すべて同期 API で、デバイスごとのワーカースレッドから呼ばれる (HID 往復でブロック可)。

## 3. HID++ トランスポート設計

### 3.1 接続経路

- ベンダー ID は Logitech `0x046D`。設定用インターフェースは usage page `0xFF00`。
- **Unifying レシーバー** (PID `0xC52B` 等) 経由: レシーバー自体が HID デバイスとして見え、
  配下の機器は **デバイスインデックス 1–6** でアドレス指定する。K860 / MX Ergo とも同梱レシーバーは Unifying。
- レポート: short `0x10` (7B) / long `0x11` (20B)。HID++ 2.0 の要求は long を使う。
  フレーム = `[report_id][device_idx][feature_idx][function<<4 | sw_id][params...]`。
  エラー応答は `0x8F` / `0xFF`。
- ソフトウェア ID (sw_id) は自前アプリ専用の値を使い、Options+ や他ツールと応答を取り合わないようにする。
- 配下デバイスの発見: インデックス 1–6 に ROOT フィーチャー経由で ping し、応答したものだけを
  `scan()` 結果に載せる (スリープ中の機器はタイムアウト → 既存ドライバの休眠検知と同じ扱いにする)。

### 3.2 フィーチャー発見

1. ROOT (`0x0000`) の `getFeature(FEATURE_SET)` で FEATURE_SET のインデックスを得る
2. FEATURE_SET (`0x0001`) で対応フィーチャー ID の一覧を列挙し、ID→インデックス表を作る
3. 以後の全操作はこの表経由。**機種名ではなくフィーチャー有無で caps を組み立てる**
   (本家の「caps ベースで自動検出」の流儀とも一致する)

### 3.3 実装時の参照資料とライセンス

- HID++ 2.0 仕様ドラフト (Logitech, 2012) と Solaar のフィーチャー一覧ドキュメントを「仕様の読み物」として使う
- **Solaar 本体は GPL 系のためコードを移植しない**。実装は仕様 + MIT の libratbag の HID++ 実装を参照して新規に書く
- device-hub 本体は Apache-2.0 / MIT デュアル。複製リポジトリはプライベート管理とし、公開はしない前提

## 4. 機種別スコープ

### 4.1 ERGO K860 (キーボード)

Solaar の実機ダンプで HID++ 4.5 / 31 フィーチャーを確認済み。

| 設定 | フィーチャー | 実装方法 | フェーズ |
|---|---|---|---|
| 電池表示 | BATTERY_STATUS `0x1000` | caps.battery = true、定期読み | 1 |
| 機種名・FW 表示 | DEVICE_NAME `0x0005` / FW_VERSION `0x0003` | info() に反映 | 1 |
| Fn 切替 (F キー優先⇔メディアキー優先) | K375S FN INVERSION `0x40A3` | 汎用 SettingSpec のトグル | 2 |
| キー無効化 (Caps Lock 等) | disable-keys 相当 ※ID は実機ダンプで確定 | 汎用 SettingSpec のトグル群 | 2 |
| F キー等の割り当て変更 | REPROG CONTROLS V4 `0x1B04` (24 キー、divert 可) | キー表 (CID) を持つ本格実装 | 3 |
| ホスト切替 | CHANGE_HOST `0x1814` | アクションとして提供 (任意) | 3 |

### 4.2 MX Ergo (トラックボール)

| 設定 | フィーチャー | 実装方法 | フェーズ |
|---|---|---|---|
| 電池表示 | BATTERY_STATUS `0x1000` 系 | caps.battery = true | 1 |
| ポインタ速度 | POINTER_SPEED `0x2205` | 汎用 SettingSpec のスライダー (倍率) | 2 |
| サムボタン等の割り当て変更 | REPROG CONTROLS V4 `0x1B04` | ボタン表 (CID) を持つ本格実装 | 3 |
| ホスト切替 | CHANGE_HOST `0x1814` | アクション (任意) | 3 |

※ MX Ergo は固定 DPI センサーのため `0x2201` (ADJUSTABLE_DPI) は前提にしない。
Options+ の「ポインタ速度」が `0x2205` 相当。実機のフィーチャー一覧で最終確定する (後回しリスト参照)。

## 5. フェーズ計画

- **Phase 0 — 土台**: プライベート複製リポジトリ作成 (完了次第)、`DriverKind::Hidpp` 追加、
  registry に Unifying レシーバー行 (046D:C52B, verified=false) を登録 → UI に「検出済み・未対応」で出る状態
- **Phase 1 — 読む**: `hidpp.rs` トランスポート (送受信・エラー処理・タイムアウト)、
  フィーチャー発見、電池・機種名・FW の読み取り。fixtures + Mock テストで実機なしでも検証可能にする
- **Phase 2 — 書く (基本設定)**: K860 の Fn 切替、MX Ergo のポインタ速度。汎用 SettingSpec 経由なので UI 改修なし
- **Phase 3 — 割り当て**: `0x1B04` のキー/ボタン表と割り当て変更。既存の「ボタン」「キー割り当て」画面の
  caps (MouseCaps / KeyboardCaps) に載せるか、汎用設定で済ませるかは Phase 2 の結果を見て判断
- **Phase 4 — 仕上げ**: スリープ検知と HubEvent 通知、プロファイル/プロセス連動 (アプリ側の既存機能に乗る)、
  ドキュメント整備

実装は opencode (モデルローテーション) に細分化して渡し、検証はレヴィが担う通常フロー。

## 6. テスト方針

- 本家の流儀に合わせ `crates/devhub-hid/fixtures/logi-k860/` `logi-mx-ergo/` に
  要求/応答フレーム (.bin + .md) を保存し、Mock Channel の単体テストを書く
- 検証用 example を追加する: `logienum` (レシーバー配下の列挙とフィーチャー一覧ダンプ)、
  `logie2e` (電池→Fn 切替往復など、既存の `htse2e` と同形式)
- 実機検証は Windows 機でしかできないため、ログ出力 (送受信フレームのダンプ) を最初から組み込む

## 7. リスクと注意

- **Options+ との競合**: HID++ 自体は sw_id で共存できるが、Options+ が起動していると
  設定を上書きされる可能性がある。運用では Options+ を終了/アンインストールして使う前提
- **書き込みの安全性**: Fn 切替・ポインタ速度はいずれもデバイス設定の読み書きで、
  工場リセット級の危険操作は扱わない。割り当ての divert は永続化されるため、
  Phase 3 では「既定に戻す」導線を必ず用意する
- **Bluetooth 直結**: 経路が変わる (レシーバーを介さない)。MVP は Unifying レシーバー経由に絞り、
  BT は後回しリスト

## 8. 後回しリスト (確認事項 — 作業は止めない)

1. ご主人様の K860 / MX Ergo の接続方式 (Unifying レシーバーか Bluetooth か) と、
   Windows での列挙結果 (`enum` example の出力)。Phase 1 の fixtures 採取時に必要
2. MX Ergo 実機のフィーチャー一覧ダンプ (0x2205 の有無と範囲の確定)
3. K860 のキー無効化フィーチャー ID の確定
4. 実機デバッグの進め方 (ビルド済み exe を渡す / ご主人様側で cargo ビルド、等) — Phase 1 完了時点でよい
5. リポジトリ名は仮で `device-hub-logi` とした (変更はいつでも可)
