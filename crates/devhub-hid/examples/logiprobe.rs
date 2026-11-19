//! Logitech HID++ 診断 v9: Fn+Esc の物理トグルで 0x40A3 応答のどのバイトが
//! 状態かを特定する。
//!
//! get 応答 [00 00 01 01] の意味と、set が効かない理由を切り分けるため、
//! キーボード本体の Fn+Esc で状態を変えてもらい、応答の差分を見る。
//! 合図は stderr に出す (stdout はファイルへリダイレクトされるため)。
//! 状態バイトが分かれば、その場で「構造を丸ごと返す set」も試し、最後は
//! Fn+Esc で元に戻してもらう。

use std::io::BufRead;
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

fn wait_enter(msg: &str) {
    eprintln!("\n>>> {msg} <<<");
    let stdin = std::io::stdin();
    let mut line = String::new();
    let _ = stdin.lock().read_line(&mut line);
}

fn params_of(frame: &[u8]) -> &[u8] {
    frame.get(4..).unwrap_or(&[])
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
            let Some(fnx) = s.feature_index(0x40A3) else {
                continue;
            };
            println!("slot {slot}: fn-swap state hunt (feature idx {fnx})");
            // fn0..fn3 の get を全部見る (状態が別 function にある可能性)。
            for f in 0..4u8 {
                match s.request(fnx, (f << 4) | SW, &[]) {
                    Ok(r) => println!("  get fn{f}: {}", hex(&r)),
                    Err(e) => println!("  get fn{f}: {e}"),
                }
            }
            let Ok(a) = s.request(fnx, SW, &[]) else {
                continue;
            };
            println!("  get A (before toggle): {}", hex(&a));
            wait_enter("K860 で Fn+Esc を押して Fn ロックを切り替えてから Enter");
            let Ok(b) = s.request(fnx, SW, &[]) else {
                continue;
            };
            println!("  get B (after toggle):  {}", hex(&b));
            let (pa, pb) = (params_of(&a), params_of(&b));
            let diff: Vec<usize> = (0..pa.len().min(pb.len()))
                .filter(|&i| pa[i] != pb[i])
                .collect();
            println!("  diff param bytes: {diff:?}");
            wait_enter("もう一度 Fn+Esc を押して元の状態に戻してから Enter");
            let Ok(c) = s.request(fnx, SW, &[]) else {
                continue;
            };
            println!("  get C (restored): {} (== A: {})", hex(&c), c == a);
            // 状態バイトが 1 つに絞れたら、構造丸ごとの set で再現できるか試す。
            if diff.len() == 1 {
                let i = diff[0];
                let mut p = pa.to_vec();
                p[i] = pb[i];
                let _ = s.request(fnx, (1 << 4) | SW, &p);
                if let Ok(d4) = s.request(fnx, SW, &[]) {
                    println!(
                        "  echo-struct set -> get D: {} (== B: {})",
                        hex(&d4),
                        d4 == b
                    );
                }
                // 元に戻す (A の構造をそのまま返す)。
                let _ = s.request(fnx, (1 << 4) | SW, pa);
                if let Ok(e) = s.request(fnx, SW, &[]) {
                    println!("  echo-struct restore -> get E: {} (== A: {})", hex(&e), e == a);
                }
            }
        }
    }
}
