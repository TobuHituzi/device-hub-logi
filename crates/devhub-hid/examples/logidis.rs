//! Logitech HID++ 診断: キー無効化フィーチャー (0x4521) の読み取り確認。
//!
//! Fロック (0x00DE) は divert 不可と判明したため、無効化の別経路である
//! 0x4521 (KEYBOARD_DISABLE_KEYS) が K860 で何を無効化できるかを読む。
//! 書き込みは一切しない (fn0 = 対応マスク、fn1 = 現在の無効化マスク)。
//! ついでに 0x4522 / 0x4523 の fn0 も生で表示する。
//!
//! ビット対応 (Solaar の special_keys.DISABLE より):
//! bit0 Caps Lock / bit1 Num Lock / bit2 Scroll Lock / bit3 Insert /
//! bit4 Win。それ以外のビットはデバイス固有の可能性があり未知。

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

fn decode_mask(mask: u8) -> String {
    let names = ["Caps Lock", "Num Lock", "Scroll Lock", "Insert", "Win"];
    let mut parts = Vec::new();
    for i in 0..8 {
        if mask & (1 << i) != 0 {
            if i < names.len() {
                parts.push(names[i].to_string());
            } else {
                parts.push(format!("unknown bit{i}"));
            }
        }
    }
    if parts.is_empty() {
        "(none)".into()
    } else {
        parts.join(", ")
    }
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
            let Some(fdis) = s.feature_index(0x4521) else {
                continue;
            };
            done = true;
            println!("=== slot {slot}: 0x4521 KEYBOARD_DISABLE_KEYS at idx {fdis} ===");
            match s.request(fdis, SW, &[]) {
                Ok(f) => {
                    let mask = f.get(4).copied().unwrap_or(0);
                    println!("fn0 capability mask: {} -> byte {mask:#04x} = {}", hex(&f), decode_mask(mask));
                }
                Err(e) => println!("fn0 -> {e}"),
            }
            match s.request(fdis, (1 << 4) | SW, &[]) {
                Ok(f) => {
                    let mask = f.get(4).copied().unwrap_or(0);
                    println!("fn1 current disabled: {} -> byte {mask:#04x} = {}", hex(&f), decode_mask(mask));
                }
                Err(e) => println!("fn1 -> {e}"),
            }
            for (id, name) in [(0x4522u16, "DISABLE_KEYS_BY_USAGE"), (0x4523, "DISABLE_CONTROLS")] {
                if let Some(fx) = s.feature_index(id) {
                    match s.request(fx, SW, &[]) {
                        Ok(f) => println!("{id:04x} {name} (idx {fx}) fn0: {}", hex(&f)),
                        Err(e) => println!("{id:04x} {name} (idx {fx}) fn0 -> {e}"),
                    }
                } else {
                    println!("{id:04x} {name}: not present");
                }
            }
        }
    }
    if !done {
        println!("TARGET NOT FOUND (K860 asleep or not on this receiver?)");
    }
    println!("done.");
}
