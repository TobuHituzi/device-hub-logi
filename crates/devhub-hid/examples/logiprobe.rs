//! Logitech HID++ 診断 v12: Phase 3 の書き込み実験 — 0x1B04 の fn3 形式を
//! MX Ergo の「戻る」ボタン (CID 0x0053) で確かめる。
//!
//! 手順: 現在の報告を読む → 同じ内容を書き戻す (無変化のはず) →
//! 割り当て先だけ Forward (0x0056) に変える → 元に戻す。
//! 各段階で fn2 を読み直して表示し、最後は必ず元の状態への復帰を試みる。

use std::time::{Duration, Instant};

fn hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

const SW: u8 = 0x07;
const TARGET_CID: u16 = 0x0053; // MX Ergo 戻るボタン
const TEST_TID: u16 = 0x0056; // Forward に化かす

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

fn show(label: &str, r: &Result<Vec<u8>, String>) {
    match r {
        Ok(f) => println!("  {label}: {}", hex(f)),
        Err(e) => println!("  {label}: {e}"),
    }
}

fn main() {
    let api = hidapi::HidApi::new().unwrap();
    for d in api.device_list() {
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
            // 対象 CID を持つスロットだけ実験する (MX Ergo)。
            let Some(orig) = reporting(&s, fnx, TARGET_CID) else {
                continue;
            };
            let Some(op) = orig.get(4..) else { continue };
            if op.len() < 5 || op[0..2] != TARGET_CID.to_be_bytes() {
                continue;
            }
            let orig_flags = op[2];
            let orig_tid = u16::from_be_bytes([op[3], op[4]]);
            println!(
                "slot {slot}: fn3 experiment on CID {TARGET_CID:04x} (flags {orig_flags:#04x}, tid {orig_tid:04x})"
            );
            println!("  orig fn2: {}", hex(&orig));
            let set = |flags: u8, tid: u16| {
                let mut p = TARGET_CID.to_be_bytes().to_vec();
                p.push(flags);
                p.extend_from_slice(&tid.to_be_bytes());
                s.request(fnx, (3 << 4) | SW, &p)
            };
            // 1) 同じ内容を書き戻す。
            show("set same -> reply", &set(orig_flags, orig_tid));
            show("fn2 after same", &reporting(&s, fnx, TARGET_CID).ok_or("no reply".into()));
            // 2) 割り当て先だけ変える。
            show("set tid=Forward -> reply", &set(orig_flags, TEST_TID));
            show("fn2 after change", &reporting(&s, fnx, TARGET_CID).ok_or("no reply".into()));
            // 3) 必ず元に戻す。
            show("restore -> reply", &set(orig_flags, orig_tid));
            match reporting(&s, fnx, TARGET_CID) {
                Some(f) => println!(
                    "  fn2 after restore: {} (== orig: {})",
                    hex(&f),
                    f == orig
                ),
                None => println!("  fn2 after restore: no reply (要確認!)"),
            }
        }
    }
}
