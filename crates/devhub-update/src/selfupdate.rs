//! アプリ本体の自動更新 (GitHub Releases + minisign)。
//!
//! 流れ:
//! 1. `releases/latest` を取得し、タグのバージョンをアプリのバージョンと比較する。
//! 2. 新しい版があれば `device-hub-<version>.exe` と `.minisig` をダウンロードする。
//! 3. minisign 署名を、アプリに埋め込んだ公開鍵で検証する。trusted comment が
//!    `file:<asset> version:<version>` と完全に一致することも確かめる
//!    (古い版や別ファイルへの署名をすり替えて渡されないようにするため)。
//! 4. 実行中の exe を `.old` にリネームし、検証済みの新しい exe を元の場所へ置いて
//!    起動し直す。`.old` は次回起動時に片付ける。
//!
//! 配布する zip (`device-hub-<version>-windows-x64.zip`) は手動インストール用で、
//! OBS プラグインなども含む。アプリ本体の自動更新は単体 exe だけを差し替える
//! (OBS プラグインは OBS が読み込んでいるため、アプリからは触らない)。

use crate::{version_newer, UpdateError};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// フォークのリリース署名鍵 (minisign 公開鍵)。これ以外の鍵の署名は受け付けない。
pub const PUBLIC_KEYS: [&str; 1] = ["RWTGUARYNH//0jsig7zR8A2XB3A2VnsZ56HJ4ht+EHRfHml7jDMjyxlt"];

const RELEASES_LATEST: &str =
    "https://api.github.com/repos/TobuHituzi/device-hub-logi/releases/latest";
const REPO_URL: &str = "https://github.com/TobuHituzi/device-hub-logi";
/// ダウンロードする exe の上限 (異常に巨大な応答でメモリを食い潰さない)。
const MAX_ASSET_BYTES: u64 = 256 * 1024 * 1024;

/// 更新チェックの結果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckResult {
    /// 最新版と同じ (または公開されている版の方が古い)。
    UpToDate { latest: String },
    /// 新しい版が公開されている。
    Newer(ReleaseInfo),
}

/// 新しいリリースの情報。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseInfo {
    /// バージョン ("0.4.0")。
    pub version: String,
    /// タグ ("v0.4.0")。
    pub tag: String,
    /// 自動更新でダウンロードする exe のアセット名。
    pub asset: String,
    pub download_url: String,
    pub signature_url: String,
    /// リリースノート (GitHub の body)。空のこともある。
    pub notes: String,
    /// リリースページの URL。
    pub page_url: String,
}

/// 署名の検証失敗の種類。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigError {
    /// どの公開鍵でも検証できなかった (改ざん・別鍵・署名の形ではない)。
    Invalid,
    /// 署名は正しいが、別のファイル名・別バージョン向けのもの。
    Mismatch,
}

impl std::fmt::Display for SigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SigError::Invalid => write!(f, "署名が不正です"),
            SigError::Mismatch => write!(f, "別のファイルまたはバージョンの署名です"),
        }
    }
}

impl std::error::Error for SigError {}

/// 自動更新でダウンロードする実行ファイルのアセット名。
pub fn asset_name(version: &str) -> String {
    format!("device-hub-{version}.exe")
}

/// 手動インストール用 zip のアセット名。
pub fn zip_asset_name(version: &str) -> String {
    format!("device-hub-{version}-windows-x64.zip")
}

/// `current` と比べて新しいリリースがあるか GitHub API で確認する。
pub fn check_latest(current: &str) -> Result<CheckResult, UpdateError> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(8))
        .timeout(Duration::from_secs(12))
        .build();
    let res = agent
        .get(RELEASES_LATEST)
        .set("User-Agent", "device-hub-logi-updater")
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| UpdateError(format!("GitHub API: {e}")))?;
    let json: serde_json::Value = res
        .into_json()
        .map_err(|e| UpdateError(format!("GitHub API の JSON: {e}")))?;
    let tag = json
        .get("tag_name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| UpdateError("リリースに tag_name がありません".into()))?
        .trim()
        .to_string();
    let version = tag.trim_start_matches(['v', 'V']).to_string();
    if version.is_empty() {
        return Err(UpdateError("リリースのバージョンが空です".into()));
    }
    if !version_newer(&version, current) {
        return Ok(CheckResult::UpToDate { latest: version });
    }
    let asset = asset_name(&version);
    let sig_name = format!("{asset}.minisig");
    let assets = json
        .get("assets")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let url_of = |name: &str| -> Option<String> {
        assets.iter().find_map(|a| {
            let n = a.get("name").and_then(|v| v.as_str())?;
            if n != name {
                return None;
            }
            a.get("browser_download_url")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
    };
    let download_url = url_of(&asset)
        .ok_or_else(|| UpdateError(format!("リリースに {asset} がありません")))?;
    let signature_url = url_of(&sig_name)
        .ok_or_else(|| UpdateError(format!("リリースに {sig_name} がありません")))?;
    let notes = json
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let page_url = json
        .get("html_url")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{REPO_URL}/releases/tag/{tag}"));
    Ok(CheckResult::Newer(ReleaseInfo {
        version,
        tag,
        asset,
        download_url,
        signature_url,
        notes,
        page_url,
    }))
}

fn fetch(agent: &ureq::Agent, url: &str, limit: u64) -> Result<Vec<u8>, UpdateError> {
    let res = agent
        .get(url)
        .set("User-Agent", "device-hub-logi-updater")
        .call()
        .map_err(|e| UpdateError(format!("ダウンロード: {e}")))?;
    let mut buf = Vec::new();
    res.into_reader()
        .take(limit + 1)
        .read_to_end(&mut buf)
        .map_err(|e| UpdateError(format!("ダウンロードの読み取り: {e}")))?;
    if buf.len() as u64 > limit {
        return Err(UpdateError("配布物が大きすぎます".into()));
    }
    Ok(buf)
}

/// 署名検証に使うタイムアウト付きのエージェント。
fn download_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .build()
}

/// リリースの exe と署名をダウンロードし、検証してから中身を返す。
pub fn download_and_verify(info: &ReleaseInfo) -> Result<Vec<u8>, UpdateError> {
    let agent = download_agent();
    let data = fetch(&agent, &info.download_url, MAX_ASSET_BYTES)?;
    let sig = fetch(&agent, &info.signature_url, 64 * 1024)?;
    let sig = String::from_utf8(sig).map_err(|_| UpdateError("署名ファイルが文字列ではありません".into()))?;
    verify_signature(&data, &sig, &info.asset, &info.version)
        .map_err(|e| UpdateError(format!("更新ファイルの署名検証に失敗しました: {e}")))?;
    if !data.starts_with(b"MZ") {
        return Err(UpdateError("更新ファイルが Windows の実行ファイルではありません".into()));
    }
    Ok(data)
}

/// 埋め込み公開鍵で署名を検証し、trusted comment が要求したファイル・バージョンに
/// 完全一致することを確かめる。
pub fn verify_signature(
    data: &[u8],
    signature: &str,
    asset: &str,
    version: &str,
) -> Result<(), SigError> {
    verify_with(&PUBLIC_KEYS, data, signature, asset, version)
}

/// 検証本体 (テストでは専用の鍵を渡す)。
pub fn verify_with(
    keys: &[&str],
    data: &[u8],
    signature: &str,
    asset: &str,
    version: &str,
) -> Result<(), SigError> {
    let Ok(signature) = minisign_verify::Signature::decode(signature) else {
        return Err(SigError::Invalid);
    };
    let signed = keys
        .iter()
        .filter_map(|key| minisign_verify::PublicKey::from_base64(key).ok())
        // リリースワークフローは minisign のレガシー形式 (`-l`) で署名する。
        // 事前ハッシュ形式の署名も受け付ける。
        .any(|key| key.verify(data, &signature, true).is_ok());
    if !signed {
        return Err(SigError::Invalid);
    }
    let expected = format!("file:{asset} version:{version}");
    if signature.trusted_comment() == expected {
        Ok(())
    } else {
        Err(SigError::Mismatch)
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

/// 実行中の exe の `.old` パス。
pub fn old_exe_path() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .map(|p| with_suffix(&p, ".old"))
}

/// 検証済みの新しい exe で実行中の exe を置き換え、新しいプロセスを起動する。
/// 成功したら呼び出し側はこのプロセスを終了する。
pub fn apply_update(data: &[u8]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("実行ファイルの場所を取得できません: {e}"))?;
    let old = with_suffix(&exe, ".old");
    let tmp = with_suffix(&exe, ".new");
    // 前回の残骸 (.old / .new) を先に片付ける。消せなくても続行する
    // (別インスタンスの起動中などは後で次回起動時に片付く)。
    let _ = std::fs::remove_file(&old);
    let _ = std::fs::remove_file(&tmp);
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)
            .map_err(|e| format!("更新ファイルを書き込めません: {e}"))?;
        f.write_all(data)
            .and_then(|_| f.sync_all())
            .map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                format!("更新ファイルを書き込めません: {e}")
            })?;
    }
    // 実行中の exe は Windows でもリネームできる (削除・上書きはできない)。
    std::fs::rename(&exe, &old).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("実行中のファイルを退避できません: {e}")
    })?;
    if let Err(e) = std::fs::rename(&tmp, &exe) {
        // 失敗したら元の exe に戻す。
        let _ = std::fs::rename(&old, &exe);
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("新しいファイルを配置できません: {e}"));
    }
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    match std::process::Command::new(&exe).args(&args).spawn() {
        Ok(_) => Ok(()),
        Err(e) => {
            // 起動できなければ元に戻す。
            let _ = std::fs::remove_file(&exe);
            let _ = std::fs::rename(&old, &exe);
            Err(format!("新しいバージョンを起動できません: {e}"))
        }
    }
}

/// 前回の更新で残った `.old` と `.new` を片付ける (失敗しても無視)。
pub fn cleanup_old_exe() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let _ = std::fs::remove_file(with_suffix(&exe, ".old"));
    let _ = std::fs::remove_file(with_suffix(&exe, ".new"));
}

/// 起動直後は古いプロセスの終了と重なって `.old` を消せないことがあるため、
/// 少し待ちながら再試行する。バックグラウンドスレッドから呼ぶ。
pub fn cleanup_old_exe_retry() {
    let Some(old) = old_exe_path() else {
        return;
    };
    for _ in 0..15 {
        cleanup_old_exe();
        if !old.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestKey {
        pk: minisign::PublicKey,
        sk: minisign::SecretKey,
    }

    impl TestKey {
        fn new() -> Self {
            let pair = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
            Self {
                pk: pair.pk,
                sk: pair.sk,
            }
        }

        fn public(&self) -> String {
            self.pk.to_base64()
        }

        fn sign(&self, data: &[u8], asset: &str, version: &str) -> String {
            minisign::sign(
                None,
                &self.sk,
                data,
                Some(&format!("file:{asset} version:{version}")),
                None,
            )
            .unwrap()
            .to_string()
        }
    }

    #[test]
    fn version_compare_cases() {
        assert!(version_newer("0.4.0", "0.3.0"));
        assert!(version_newer("0.10.0", "0.4.0"));
        assert!(version_newer("v0.4.0", "0.3.9"));
        assert!(version_newer("1.0", "0.9.9"));
        assert!(!version_newer("0.4.0", "0.4.0"));
        assert!(!version_newer("v0.4.0", "0.4.0"));
        assert!(!version_newer("0.3.9", "0.4.0"));
        // 数字として解釈できない版は「新しくない」扱い。
        assert!(!version_newer("latest", "0.4.0"));
        assert!(!version_newer("", "0.4.0"));
    }

    #[test]
    fn signed_download_passes() {
        let key = TestKey::new();
        let asset = asset_name("0.4.0");
        let sig = key.sign(b"new exe", &asset, "0.4.0");
        let public = key.public();
        assert_eq!(
            verify_with(&[&public], b"new exe", &sig, &asset, "0.4.0"),
            Ok(())
        );
    }

    #[test]
    fn tampered_or_foreign_signature_is_refused() {
        let key = TestKey::new();
        let other = TestKey::new();
        let asset = asset_name("0.4.0");
        let sig = key.sign(b"new exe", &asset, "0.4.0");
        let public = key.public();
        // 1 バイト改ざん。
        assert_eq!(
            verify_with(&[&public], b"new exF", &sig, &asset, "0.4.0"),
            Err(SigError::Invalid)
        );
        // 別の鍵で署名。
        let forged = other.sign(b"new exe", &asset, "0.4.0");
        assert_eq!(
            verify_with(&[&public], b"new exe", &forged, &asset, "0.4.0"),
            Err(SigError::Invalid)
        );
        // 署名ファイルではない。
        assert_eq!(
            verify_with(&[&public], b"new exe", "<html>404</html>", &asset, "0.4.0"),
            Err(SigError::Invalid)
        );
    }

    #[test]
    fn signature_for_another_file_or_version_is_refused() {
        let key = TestKey::new();
        let public = key.public();
        let old = key.sign(b"old exe", &asset_name("0.3.0"), "0.3.0");
        assert_eq!(
            verify_with(
                &[&public],
                b"old exe",
                &old,
                &asset_name("0.4.0"),
                "0.4.0"
            ),
            Err(SigError::Mismatch)
        );
        let zip = key.sign(b"zip", &zip_asset_name("0.4.0"), "0.4.0");
        assert_eq!(
            verify_with(
                &[&public],
                b"zip",
                &zip,
                &asset_name("0.4.0"),
                "0.4.0"
            ),
            Err(SigError::Mismatch)
        );
        // trusted comment に余分な文字が付いたものは「完全一致」ではないので拒否。
        let extra = minisign::sign(
            None,
            &key.sk,
            &b"exe"[..],
            Some(&format!("file:{} version:0.4.0 extra", asset_name("0.4.0"))),
            None,
        )
        .unwrap()
        .to_string();
        assert_eq!(
            verify_with(
                &[&public],
                b"exe",
                &extra,
                &asset_name("0.4.0"),
                "0.4.0"
            ),
            Err(SigError::Mismatch)
        );
    }

    #[test]
    fn built_in_key_is_this_forks_key() {
        assert!(PUBLIC_KEYS
            .iter()
            .all(|k| minisign_verify::PublicKey::from_base64(k).is_ok()));
        assert_eq!(
            PUBLIC_KEYS,
            ["RWTGUARYNH//0jsig7zR8A2XB3A2VnsZ56HJ4ht+EHRfHml7jDMjyxlt"]
        );
    }
}
