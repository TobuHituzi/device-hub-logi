//! Logitech HID++ 診断: Fロックキー (CID 0x00DE) が切り替わらない件の切り分け。
//!
//! アプリで Fロックの割り当てを変えても効かない件について、デバイス側の
//! 応答を直接確認する。あわせて Fn 切替 (0x40A3) の書き込み経路も往復で
//! 確認する。すべての変更は最後に元の値へ書き戻し、一致を検証する。
//!
//! 確認項目:
//! - スロットの全フィーチャー ID 一覧 (キー無効化系フィーチャーの有無)
//! - 0x00DE と 0x00D4 (検索キー、正常対照) の fn1 フラグ (bit5 = divert 可)
//! - 0x00DE へのタスク書き込み (fn3) が読み戻しに反映されるか
//! - 0x00DE への divert 書き込み (fn3) が読み戻しに反映されるか
//! - 0x40A3 の状態反転 → 読み戻し → 復帰

use std::time::{Duration, Instant};

fn hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

const SW: u8 = 0x07;
const FLOCK_CID: u16 = 0x00DE; // K860 Fロック
const SEARCH_CID: u16 = 0x00D4; // K860 検索キー (正常対照)
const TEST_TID: u16 = 0x00E5; // 再生/一時停止

struct Raw<'a> {
    dev: &'a hidapi::HidDevice,
    addr: u8,
}

impl Raw<'_> {
    fn request(&self, feat: u8, func: u8, params: &[u8]) -> Result<Vec<u8>, String> {
        let mut frame = vec![0x11, self.addr, feat, func];
        frame.extend_from_slice(params);
        frame.resize(20, 0);
        let mut buf = [0u8; 64];
        for _ in 0..3 {
            match self.dev.read_timeout(&mut buf, 30) {
                Ok(n) if n > 0 => continue,
                _ => break,
            }
        }
        self.dev.write(&frame).map_err(|e| format!("write: {e}"))?;
        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            let remain = deadline.saturating_duration_since(Instant::now());
            if remain.is_zero() {
                return Err("timeout".into());
            }
            let n = self
                .dev
                .read_timeout(&mut buf, remain.as_millis() as i32)
                .map_err(|e| format!("read: {e}"))?;
            if n == 0 {
                return Err("timeout".into());
            }
            let f = &buf[..n];
            if f.len() < 4 || f[0] != 0x11 || f[1] != self.addr {
                continue;
            }
            if f[2] == 0xFF || (f[2] == feat && (f[3] & 0x0F) == SW) {
                return Ok(f.to_vec());
            }
        }
    }

    fn feature_index(&self, id: u16) -> Option<u8> {
        let r = self.request(0, SW, &id.to_be_bytes()).ok()?;
        match r.get(4).copied() {
            Some(0) | None => None,
            Some(i) => Some(i),
        }
    }
}

fn reporting(s: &Raw, fnx: u8, cid: u16) -> Option<Vec<u8>> {
    s.request(fnx, (2 << 4) | SW, &cid.to_be_bytes()).ok()
}

fn set_reporting(s: &Raw, fnx: u8, cid: u16, flags: u8, tid: u16) -> Result<Vec<u8>, String> {
    let mut p = cid.to_be_bytes().to_vec();
    p.push(flags);
    p.extend_from_slice(&tid.to_be_bytes());
    s.request(fnx, (3 << 4) | SW, &p)
}

fn parse_reporting(f: &[u8]) -> Option<(u8, u16)> {
    let op = f.get(4..)?;
    if op.len() < 5 {
        return None;
    }
    Some((op[2], u16::from_be_bytes([op[3], op[4]])))
}

/// fn1 を走査して対象 CID の情報フレームを返す。
fn control_info(s: &Raw, fnx: u8, cid: u16) -> Option<Vec<u8>> {
    let count = s
        .request(fnx, SW, &[])
        .ok()
        .and_then(|f| f.get(4).copied())
        .unwrap_or(0);
    for idx in 0..count {
        if let Ok(f) = s.request(fnx, (1 << 4) | SW, &[idx]) {
            if let Some(op) = f.get(4..) {
                if op.len() >= 2 && op[0..2] == cid.to_be_bytes() {
                    return Some(f);
                }
            }
        }
    }
    None
}

fn main() {
    let api = hidapi::HidApi::new().unwrap();
    let mut done = false;
    for d in api.device_list() {
        if done {
            break;
        }
        if d.vendor_id() != 0x046D || d.usage_page() != 0xFF00 || d.usage() != 2 {
            continue;
        }
        let dev = match api.open_path(d.path()) {
            Ok(v) => v,
            Err(_) => continue,
        };
        for slot in 1..=6u8 {
            let s = Raw { dev: &dev, addr: slot };
            let Some(fnx) = s.feature_index(0x1B04) else {
                continue;
            };
            if control_info(&s, fnx, FLOCK_CID).is_none() {
                continue;
            }
            done = true;
            println!("=== slot {slot}: keyboard with F-lock (0x1B04 idx {fnx}) ===");

            // 全フィーチャー ID 一覧 (FEATURE_SET 経由)。
            if let Some(fs) = s.feature_index(0x0001) {
                let count = s
                    .request(fs, SW, &[])
                    .ok()
                    .and_then(|f| f.get(4).copied())
                    .unwrap_or(0);
                let mut ids = Vec::new();
                for i in 1..count {
                    if let Ok(f) = s.request(fs, (1 << 4) | SW, &[i]) {
                        if let Some(op) = f.get(4..) {
                            if op.len() >= 2 {
                                ids.push(u16::from_be_bytes([op[0], op[1]]));
                            }
                        }
                    }
                }
                println!(
                    "features ({}): {}",
                    ids.len(),
                    ids.iter()
                        .map(|i| format!("{i:04x}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                );
                for cand in [0x4521u16, 0x4522, 0x4531, 0x4220] {
                    if ids.contains(&cand) {
                        println!("  ** disable-keys candidate present: {cand:04x}");
                    }
                }
            }

            // fn1 フラグ: Fロックと検索キー (対照) を並べる。
            for cid in [FLOCK_CID, SEARCH_CID] {
                if let Some(f) = control_info(&s, fnx, cid) {
                    let op = &f[4..];
                    let flags = op.get(4).copied().unwrap_or(0);
                    println!(
                        "fn1 CID {cid:04x}: flags byte {flags:#04x} (divertable bit5: {}) raw: {}",
                        if flags & 0x20 != 0 { "YES" } else { "NO" },
                        hex(&f)
                    );
                }
            }

            // Fロックの現在の報告。
            let Some(orig) = reporting(&s, fnx, FLOCK_CID) else {
                println!("no fn2 reply for F-lock; skipping write tests");
                continue;
            };
            let Some((orig_flags, orig_tid)) = parse_reporting(&orig) else {
                continue;
            };
            println!("F-lock orig fn2: {} (flags {orig_flags:#04x}, tid {orig_tid:04x})", hex(&orig));

            // テスト A: タスク書き込みが反映されるか。
            match set_reporting(&s, fnx, FLOCK_CID, orig_flags, TEST_TID) {
                Ok(f) => println!("  set task {TEST_TID:04x} -> reply: {}", hex(&f)),
                Err(e) => println!("  set task -> {e}"),
            }
            let task_stuck = match reporting(&s, fnx, FLOCK_CID) {
                Some(f) => {
                    let now = parse_reporting(&f);
                    println!("  fn2 after task set: {} -> {:?}", hex(&f), now);
                    now.map(|(_, t)| t == TEST_TID).unwrap_or(false)
                }
                None => false,
            };
            println!("  ** task write: {}", if task_stuck { "STUCK" } else { "IGNORED/ERROR" });

            // テスト B: divert 書き込みが反映されるか (タスクは元の値で)。
            match set_reporting(&s, fnx, FLOCK_CID, orig_flags | 0x03, orig_tid) {
                Ok(f) => println!("  set divert -> reply: {}", hex(&f)),
                Err(e) => println!("  set divert -> {e}"),
            }
            let divert_stuck = match reporting(&s, fnx, FLOCK_CID) {
                Some(f) => {
                    let now = parse_reporting(&f);
                    println!("  fn2 after divert set: {} -> {:?}", hex(&f), now);
                    now.map(|(fl, _)| fl & 0x01 != 0).unwrap_or(false)
                }
                None => false,
            };
            println!("  ** divert write: {}", if divert_stuck { "STUCK" } else { "IGNORED/ERROR" });

            // 復帰: divert 解除 → 元の (flags, tid) を書き戻し → 一致確認。
            let undiv = (orig_flags & !0x03) | 0x02;
            let _ = set_reporting(&s, fnx, FLOCK_CID, undiv, orig_tid);
            match set_reporting(&s, fnx, FLOCK_CID, orig_flags, orig_tid) {
                Ok(f) => println!("  restore -> reply: {}", hex(&f)),
                Err(e) => println!("  restore -> {e}"),
            }
            match reporting(&s, fnx, FLOCK_CID) {
                Some(f) => println!("  fn2 after restore: {} (== orig: {})", hex(&f), f == orig),
                None => println!("  fn2 after restore: no reply"),
            }

            // Fn 切替 (0x40A3) の往復: 状態を読んで反転し、読み戻して復帰。
            if let Some(fni) = s.feature_index(0x40A3) {
                if let Ok(g) = s.request(fni, SW, &[]) {
                    let op = &g[4..];
                    println!("0x40A3 get: {} (state param[1] = {:?})", hex(&g), op.get(1));
                    if op.len() >= 4 {
                        let mut flipped = op[..4].to_vec();
                        flipped[1] ^= 1;
                        match s.request(fni, (1 << 4) | SW, &flipped) {
                            Ok(f) => println!("  set flipped -> reply: {}", hex(&f)),
                            Err(e) => println!("  set flipped -> {e}"),
                        }
                        if let Ok(g2) = s.request(fni, SW, &[]) {
                            let op2 = &g2[4..];
                            println!(
                                "  get after flip: {} (state = {:?}, flipped: {})",
                                hex(&g2),
                                op2.get(1),
                                op2.get(1) == flipped.get(1)
                            );
                        }
                        match s.request(fni, (1 << 4) | SW, &op[..4]) {
                            Ok(f) => println!("  restore orig -> reply: {}", hex(&f)),
                            Err(e) => println!("  restore orig -> {e}"),
                        }
                        if let Ok(g3) = s.request(fni, SW, &[]) {
                            println!("  get after restore: {} (== orig: {})", hex(&g3), g3 == g);
                        }
                    }
                }
            } else {
                println!("0x40A3 not present on this slot");
            }
        }
    }
    if !done {
        println!("TARGET NOT FOUND (K860 asleep or not on this receiver?)");
    }
    println!("done.");
}
