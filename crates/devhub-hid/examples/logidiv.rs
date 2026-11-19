//! Logitech HID++ 診断: 0x1B04 の divert (転送) 実験 — K860 の検索キー。
//!
//! アプリで割り当て (タスク) を書き換えてもキーの動作が変わらない件の
//! 切り分け用。検索キー (CID 0x00D4) を一時 divert して、押下が
//! HID++ 通知 (divertedButtonsEvent) として届くかを観察する。
//! 終了時は必ず divert 解除と元の (flags, tid) への復帰を行う。
//!
//! 手順: fn1 で対象 CID の情報を表示 → fn2 で現在の報告を読む →
//! fn3 で temporaryDiverted(bit0) + changeTemporaryDivert(bit1) を立てて
//! 書き込む → 20 秒間生フレームを観察 (この間に検索キーを数回押す) →
//! divert 解除 → 元の内容を書き戻して fn2 で一致を確認する。

use std::time::{Duration, Instant};

fn hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

const SW: u8 = 0x07;
const TARGET_CID: u16 = 0x00D4; // K860 検索キー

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
            // fn1 を走査して対象 CID の情報を探す。
            let count = s
                .request(fnx, SW, &[])
                .ok()
                .and_then(|f| f.get(4).copied())
                .unwrap_or(0);
            let mut info: Option<Vec<u8>> = None;
            for idx in 0..count {
                if let Ok(f) = s.request(fnx, (1 << 4) | SW, &[idx]) {
                    if let Some(op) = f.get(4..) {
                        if op.len() >= 2 && op[0..2] == TARGET_CID.to_be_bytes() {
                            info = Some(f.clone());
                            println!("slot {slot}: CID {TARGET_CID:04x} info (fn1 idx {idx}): {}", hex(&f));
                        }
                    }
                }
            }
            if info.is_none() {
                continue;
            }
            let Some(orig) = reporting(&s, fnx, TARGET_CID) else {
                continue;
            };
            let Some((orig_flags, orig_tid)) = parse_reporting(&orig) else {
                continue;
            };
            done = true;
            println!(
                "slot {slot}: divert experiment on CID {TARGET_CID:04x} (flags {orig_flags:#04x}, tid {orig_tid:04x})"
            );
            println!("  orig fn2: {}", hex(&orig));

            // divert ON: temporaryDiverted(0x01) + changeTemporaryDivert(0x02)。
            let div_flags = orig_flags | 0x03;
            match set_reporting(&s, fnx, TARGET_CID, div_flags, orig_tid) {
                Ok(f) => println!("  set divert -> reply: {}", hex(&f)),
                Err(e) => println!("  set divert -> {e}"),
            }
            match reporting(&s, fnx, TARGET_CID) {
                Some(f) => println!("  fn2 after divert: {}", hex(&f)),
                None => println!("  fn2 after divert: no reply"),
            }

            // 20 秒間、生フレームを観察する。
            println!(">>> 検索キーを数回押してください (20 秒間観察します) <<<");
            let start = Instant::now();
            let mut buf = [0u8; 64];
            let mut events = 0usize;
            while start.elapsed() < Duration::from_secs(20) {
                match dev.read_timeout(&mut buf, 500) {
                    Ok(n) if n > 0 => {
                        let f = &buf[..n];
                        let mark = if f.len() >= 4 && f[0] == 0x11 && f[1] == slot && f[2] == fnx && (f[3] >> 4) == 0 {
                            events += 1;
                            " <== DIVERT EVENT?"
                        } else {
                            ""
                        };
                        println!("  [{:>5.1}s] {}{}", start.elapsed().as_secs_f32(), hex(f), mark);
                    }
                    _ => {}
                }
            }
            println!("  divert-like events: {events}");

            // divert 解除: changeTemporaryDivert(0x02) を立て temporaryDiverted(0x01) を落とす。
            let undiv_flags = (orig_flags & !0x03) | 0x02;
            match set_reporting(&s, fnx, TARGET_CID, undiv_flags, orig_tid) {
                Ok(f) => println!("  unset divert -> reply: {}", hex(&f)),
                Err(e) => println!("  unset divert -> {e}"),
            }
            // 元の内容をそのまま書き戻して一致を確認する。
            match set_reporting(&s, fnx, TARGET_CID, orig_flags, orig_tid) {
                Ok(f) => println!("  restore -> reply: {}", hex(&f)),
                Err(e) => println!("  restore -> {e}"),
            }
            match reporting(&s, fnx, TARGET_CID) {
                Some(f) => println!("  fn2 after restore: {} (== orig: {})", hex(&f), f == orig),
                None => println!("  fn2 after restore: no reply"),
            }
        }
    }
    if !done {
        println!("TARGET NOT FOUND (K860 asleep or not on this receiver?)");
    }
    println!("done.");
}
