//! Logitech HID++ 診断 v10: Phase 3 の採取 — 0x1B04 (REPROG CONTROLS V4) の
//! コントロール一覧を生フレームでダンプする。
//!
//! fn0 (数) と fn1 (idx ごとのコントロール情報) の読み取りだけを行う。
//! 報告系 (fn2/fn3) は形式が確定するまで触らない (書き込み事故の防止)。

use std::time::{Duration, Instant};

fn hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

const SW: u8 = 0x07;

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
            println!("slot {slot}: reprog controls (feature idx {fnx})");
            let count = match s.request(fnx, SW, &[]) {
                Ok(r) => {
                    println!("  fn0 count frame: {}", hex(&r));
                    r.get(4).copied().unwrap_or(0)
                }
                Err(e) => {
                    println!("  fn0: {e}");
                    continue;
                }
            };
            for i in 0..count.min(40) {
                match s.request(fnx, (1 << 4) | SW, &[i]) {
                    Ok(r) => println!("  fn1 idx {i:2}: {}", hex(&r)),
                    Err(e) => println!("  fn1 idx {i:2}: {e}"),
                }
            }
        }
    }
}
