# Device HUB (device-hub-logi)

磁気スイッチキーボード・ホール効果マウス・USB DAC・Logicool (Logitech) の
HID++ 機器を、ブラウザを開かずに設定する Windows 用ネイティブアプリです。
[GPUI](https://github.com/zed-industries/zed) と Liquid Glass デザインで作られています。

**これは [pity-zxcv/device-hub](https://github.com/pity-zxcv/device-hub) のフォークです。**
Logicool (Logitech) 製品向けの機能、電池残量のトレイ表示、アプリ本体の自動更新などを追加しています。

> **重要:** 本アプリは Logicool (Logitech) の公式製品ではありません。Logitech とは提携・承認・後援関係はありません。
> 「Logicool」「Logitech」「ERGO K860」「MX Ergo」などの名称・商標は各社のものです。

![Device HUB](docs/screenshot.png)

[Windows 版のインストール・USB 計測・OBS 配信の使い方](docs/QUICKSTART_JA.md)

## このフォークで追加・変更した点

- **Logicool HID++ 対応** — ERGO K860 と MX Ergo のキー / ボタン割り当ての変更、永続割り当て (0x1C00)、キー無効化 (0x4521)、ロックキー状態表示 (0x4220)、Easy-Switch 接続先切替・連動 (0x1814 / 0x1815)、F-lock の扱い、電池残量の読み取り。
- **プリセットの上書き** — 保存済みのプロファイル / プリセットを上書き更新できるようになりました。
- **デバイスを選んでプロファイルを適用** — プロファイルの適用対象デバイスを複数から選べます。
- **アプリ連動の自動化** — アプリごとに、デバイスごとのプリセットを割り当て、そのアプリが前面の間だけ適用します。それ以外のときはデフォルトのプリセットに戻ります。旧形式 (プロファイル指定) のルール/デフォルトはそのまま動き、編集するとプリセット形式へ移行します。永続割り当て・キー無効化・接続先切替はプリセット/自動化では変更されません。マウスの Easy-Switch 切替にキーボードを連動させる設定は既定 ON です (設定で OFF にできます)。スリープ復帰・接続先切替で戻ったときは、ポインタ速度・Fn 切替・ボタン割り当て全体を自動で書き戻します (起床通知や遷移検知を取りこぼしても、定期修復で数秒以内に反映されます)。旧プロファイル名を指す自動化ルールは、同名のプリセットがあればそれを適用します。
- **電池残量のタスクバー表示** — 接続中の各デバイス (マウス・キーボード・Xbox コントローラー等) の電池残量を、タスクバーの時計の左に「種別グリフ 残量%」の横並び (ストリップ) で表示します (既定)。充電中は緑の⚡、満充電は緑の✓、残量15%以下は赤、スリープ中は薄表示で、ライト/ダークテーマと DPI に追従します。表示方式はアプリ設定で個別トレイアイコンや非表示にも切り替えられ、ピル背景の有無やデバイスごとの表示 ON/OFF も選べます。また Xbox コントローラー接続の検知応答性を高めています。
- **アプリ本体の自動更新** — GitHub Releases から最新版を取得し、minisign 署名を検証してから実行ファイルを置き換えます。
  設定の「このアプリについて」またはトレイメニューの「更新を確認」から手動確認でき、起動時にも新しい版がある場合だけ静かに通知します。
- **スリープ復帰の高速化** — HID++ 機器の起床通知 (0x1D4B / レシーバーの 0x41) を検知して、開き直しや
  全設定の読み直しを待たずに保存済みのポインタ速度と Fロック固定をその場で書き戻します (全読み直しは後段で非同期に)。
  Windows の電源復帰イベントと 2 秒ポーリングは、通知が届かない場合の保険として残しています。

## 主な機能

### マウス・キーボード・DAC

- **マウス** — DPI ステージ、ポーリングレート、ボタン割り当て (キーボードキー / ショートカット / メディアキー / マクロ)、
  ホール効果ボタンの校正、Rapid Trigger、トリガー位置、スリープ設定、電池表示。
- **磁気キーボード** — オンボードレイヤー付きキーマップ、キーごとの作動点 / ラピッドトリガー / リリースポイント、
  デッドゾーン、ライティング、高度キー (DKS / MPT / MT / TGL / SOCD / RS)、マクロ、押下深さのライブ表示、校正。
- **USB DAC** — パラメトリック EQ の編集。
- **Logicool HID++** — ERGO K860 / MX Ergo のキー・ボタン割り当て、永続割り当て (0x1C00)、キー無効化 (0x4521)、ロックキー状態表示 (0x4220)、Easy-Switch 接続先切替・連動 (0x1814 / 0x1815)、F-lock、電池残量。
- **アプリ連動** — アプリごとに割り当てたプロファイルを前面の間適用し、それ以外はデフォルトプロファイルに戻します (複数デバイス対応)。
- **OBS オーバーレイプラグイン** (`devhub_obs.dll`) — キー / ボタンの押下深さをライブ表示する単体動作のソース。
  表示オプションはすべて OBS のソースプロパティから設定できます (`docs/OBS_OVERLAY.md`)。
- **その他** — 設定・プロファイルのインポート / エクスポート、元に戻す / やり直し、プリセット、コマンドパレット、
  ファームウェア更新通知。

### 動作確認済みのデバイス

| デバイス | 備考 |
| --- | --- |
| HTS Plus Pro (有線 + 2.4GHz ドングル) | Rapid Trigger を含む全設定 |
| SU66 Max (Keebforce / Everglide) | キーマップ・キーごとの性能・ライティング・マクロ・押下深さライブ表示 |
| TP55 USB DAC | パラメトリック EQ |
| Logicool ERGO K860 / MX Ergo | HID++ キー・ボタン割り当て、永続割り当て、キー無効化、ロックキー状態表示、Easy-Switch 切替・連動、F-lock、電池残量 |
| Xbox コントローラー | 電池残量の表示 (USB / Bluetooth / ワイヤレスアダプター) |

mouse.fit の report-8 / EEPROM、xsyd など同じプロトコルを使う他の機種も、デバイス名ではなく機能 (caps) で自動検出します。

## インストールと更新

### はじめてインストールする

[GitHub Releases](https://github.com/TobuHituzi/device-hub-logi/releases) から最新の
`device-hub-<バージョン>-windows-x64.zip` をダウンロードし、好きなフォルダに展開して
`device-hub.exe` を起動してください。インストーラーは不要です。

OBS プラグイン (`devhub_obs`) を使う場合は、zip に含まれる `devhub_obs` フォルダを
`%ProgramData%\obs-studio\plugins\` にコピーして OBS を再起動します。

### 2 回目以降の更新 (自動更新)

一度手動でインストールすれば、その後はアプリ内から更新できます。

1. 起動時に新しいバージョンを静かに確認します (新しい版がある場合だけ通知)。
2. 設定の「このアプリについて」カード、またはトレイメニューの「更新を確認」から手動でも確認できます。
3. 「更新する」を選ぶと、GitHub Releases から `device-hub-<バージョン>.exe` と署名ファイルをダウンロードし、
   minisign 署名を検証してから実行ファイルを置き換えて再起動します。
4. 古い実行ファイルは次回起動時に自動で削除されます。

更新の確認を起動時に自動で行うかどうかは、アプリ設定の「アプリの更新」から切り替えられます。
配布物はすべてリリースワークフローで minisign 署名され、公開鍵はアプリに埋め込まれています。

## 必要環境

- Windows 10 / 11 (x64)
- Rust 1.95.0 (`rust-toolchain.toml` で固定)

## ビルドと実行

```sh
cargo run --release -p device-hub      # 実機 (見つからなければデモにフォールバック)
DEVHUB_DEMO=1 cargo run -p device-hub  # デモモード (実機不要)
cargo test --workspace
cargo clippy --workspace
```

`device-hub.exe` はフォントとアイコンを埋め込んだ単体のポータブル実行ファイルです。
設定は `%APPDATA%\DeviceHub\` に保存されます。

### リリース用パッケージの作成

PowerShell で次を実行します。

```powershell
cargo build --release --locked -p device-hub -p devhub-obs
./scripts/package-windows.ps1
```

`dist/` に `device-hub.exe`、OBS プラグイン、ライセンス / ドキュメント類が配置されます。
`v<バージョン>` タグを push すると `.github/workflows/release.yml` が署名付きリリースを作成します。

### OBS プラグインを単体でビルドする

```sh
cargo build --release -p devhub-obs
```

`target/release/devhub_obs.dll` を `%ProgramData%\obs-studio\plugins\devhub_obs\bin\64bit\` に、
`crates/devhub-obs/data/locale/` のファイルを `...\devhub_obs\data\locale\` にコピーして OBS を再起動し、
「Device HUB Live」ソースを追加します。プラグインはアプリ本体なしで動作します。

## リポジトリ構成

```
crates/devhub-core    契約 (capabilities・デバイスモデル・バックエンド trait・レジストリ・デモ)
crates/devhub-hid     Windows HID ドライバ (mouse.fit report-8/EEPROM・xsyd・ATK・HID++)
crates/device-hub     GPUI フロントエンド (Liquid Glass)
crates/devhub-obs     OBS ソースプラグイン + CPU レンダラー
crates/devhub-polling USBPcap ポーリングレート計測 (アプリ / OBS 共通)
crates/devhub-update  ファームウェア更新通知とアプリ本体の自動更新 (GitHub Releases + minisign)
vendor/               GPU 背景パッチを当てた gpui-pre / gpui-pre-windows
docs/                 プロトコルメモ・フロントエンド構成・OBS オーバーレイ・デバイス追加手順
```

## 注意事項

- ベンダーの Web 設定ツール (`mouse.fit` / `hub.xsyd.top`) を開いたまま実機を操作しないでください。HID を取り合います。
- Rapid Trigger などの設定はデバイスの EEPROM に書き込まれます。個人製作のツールなので自己責任で使用してください。
- Logicool 製品の設定の中には、デバイスやファームウェアによって書き込めないものがあります。
- 詳しい構成やデバイスの追加方法は `AGENTS.md` と `docs/` を参照してください。

プロトコルメモと検証用キャプチャは [docs/PROTOCOL_NOTES.md](docs/PROTOCOL_NOTES.md) と
[crates/devhub-hid/fixtures](crates/devhub-hid/fixtures) にあります。ベンダーの Web 配布物はソースに含まれません。

## ライセンス

[Apache License, Version 2.0](LICENSE-APACHE) または [MIT license](LICENSE-MIT) のいずれかを選択して利用できます。

同梱フォント (Geist、IBM Plex Sans JP、Zen Maru Gothic) は SIL Open Font License に従います (`THIRD_PARTY_NOTICES.md`)。
`vendor/` にはパッチを当てた GPUI (Apache-2.0、© Zed Industries) が含まれます。

特段の記載がない限り、本リポジトリへ投稿された貢献は上記のデュアルライセンスに従うものとします。
