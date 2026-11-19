# device-hub Logicool (HID++) 対応 設計書

作成: 2026-11-19 / 対象: ERGO K860・MX Ergo を Logi Options+ なしで設定できるようにする
土台: [pity-zxcv/device-hub](https://github.com/pity-zxcv/device-hub) v0.3.0 をプライベートに複製して改修

---

## 0. 進捗 (2026-11-19 昼時点)

- プライベート複製リポジトリ **TobuHituzi/device-hub-logi** 作成済み (GitHub インポート、全36コミット＋同期継続中)
- **Phase 0 完了**: `DriverKind::Hidpp` 追加 (契約は追加のみ)、registry に Unifying (046D:C52B) / Bolt (046D:C548) を登録、システム画面のドライバ名表示に対応
- **Phase 1–2 実機検証完了 (2026-11-19)**: `crates/devhub-hid/src/hidpp.rs` — HID++ トランスポート、フィーチャー発見、電池・機種名・種別・FW 読み取り、K860 の Fn 切替 (0x40A3)、MX Ergo のポインタ速度 (0x2205)。`logie2e` 実機で両機種 **ALL OK**
  - Windows では HID++ の long レポートは usage `0x0002` のコレクション (Col02) でのみ送れる (Col01 は short 専用で long は OS が拒否)。registry は 0x0002 に配線済み
  - K860 (レシーバーB slot1): 電池 50%、FW「MPK 16.0.16」、Fn 切替の読み書き往復 OK。Fn の状態は get 応答の param[1]、set は構造を丸ごと書き戻す形式 (Fn+Esc 物理トグルの差分で確定)
  - MX Ergo (slot4): 電池 90%、FW「MPM 6.3.34」、ポインタ速度 約2.07倍の書き戻し往復 OK
  - FW バージョン (0x0003) は fn0=エンティティ数、fn1(entity)=[kind][名前3文字][major][minor][build]
  - プローブは無応答スロットをもう 1 巡し、再プローブ間隔 20 秒でスリープ機器の後追いに対応
  - 検証: `cargo test` 54 件全通過
- **Phase 3** は設計ドラフト (§9) と採取用 `logiprobe` v10 (0x1B04 の読み取りダンプ) を用意済み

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

1. ~~接続方式と列挙結果~~ → **解決 (2026-11-19)**: Unifying レシーバー経由。レシーバーは 2 台あり、
   主力の 1 台に K860 (slot1) と MX Ergo (slot4)。もう 1 台の配下は short にのみ応答 (別チャンネル/旧機種)
2. ~~MX Ergo の 0x2205 有無~~ → **解決 (2026-11-19)**: あり。現在値 約2.07倍、スライダー範囲 (0.2–3.0) に収まる
3. K860 のキー無効化フィーチャー ID の確定 (候補 4521/4531/4220 — 未確定のまま保留)
4. ~~実機デバッグの進め方~~ → **解決 (2026-11-19)**: レヴィが Windows 向けにクロスビルドした exe を
   共有フォルダ経由で渡し、ご主人様が実行してログを返す方式で確定
5. リポジトリ名は仮で `device-hub-logi` とした (変更はいつでも可)

## 9. Phase 3 詳細設計ドラフト (2026-11-19、0x1B04 割り当て)

両機種とも実機のフィーチャー一覧で `0x1B04` (REPROG CONTROLS V4) の存在を確認済み。
Phase 1–2 で効いた進め方 (生フレーム採取 → 形式確定 → ドライバ実装 → e2e 往復) をそのまま踏襲する。

### 9.1 進め方

1. **採取**: logiprobe 形式の診断で、両機種のコントロール一覧 (fn0/fn1) と
   現在の割り当て報告 (fn2 相当) の生フレームを取る。形式はここで実機確定する
   (公開仕様ベースの見込み: fn0=コントロール数、fn1(idx)=[CID(2B)][TID(2B)][フラグ群]、
   報告の取得/設定が fn2/fn3。**確定までは見込みとして扱う**)
2. **読み取り実装**: コントロール表 (CID→名前、現在 TID) を読めるようにし、
   caps には「割り当て変更あり」だけ先に立てる
3. **書き込み実装**: 1 コントロールの TID 変更 + 読み直し確認。e2e は
   「1 つだけ変えて元に戻す」往復で、Phase 2 と同じ安全パターン
4. **既定に戻す**: 全コントロールを既定 TID に戻すアクションを必ず用意する
   (divert/remap は永続化されるため、戻し導線なしに書き込みを出さない)

### 9.2 スコープ順

1. **MX Ergo のボタン** (数が少なく、サムボタン等の効果が分かりやすい)
2. **K860 の F キー列・メディアキー** (数が多いので後段)

### 9.3 UI への載せ方

- MVP は汎用 `SettingSpec` の choice で賄う (ボタンごとに選択肢から割り当て先を選ぶ)。
  契約変更なしで画面に出せる
- 本格的な「ボタン割り当て」画面 (MouseCaps / KeyboardCaps) への接続は、
  MVP の使用感を見てから判断する (契約を触る場合は追加のみ + demo.rs 更新が前提)

### 9.4 未確定事項 (採取で潰す)

- fn1 のフラグバイトの意味 (remap 可否・divert 可否の区別)
- TID の値域 (割り当て先タスクの一覧。Options+ 相当の選択肢をどこまで出すか)
- K860 側で divert されるキーの扱い (押下通知を受けるだけのモードは MVP 外)
