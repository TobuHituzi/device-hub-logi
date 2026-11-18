//! Logitech HID++ 診断: レシーバー配下のデバイスとフィーチャー表を出す。
//!
//! 実機 (Windows) で実行し、出力をそのまま fixtures 化・実装確認に使う。
//!   cargo run -p devhub-hid --example logiprobe

use devhub_hid::hidpp::{probe_slot, Session};
use devhub_hid::transport::Channel;
use std::sync::Arc;

fn main() {
    let api = hidapi::HidApi::new().unwrap();
    println!("-- Logitech (046D) interfaces --");
    for d in api.device_list() {
        if d.vendor_id() == 0x046D {
            println!(
                "{:04x}:{:04x} if={} up={:04x} u={:02x} {:?}",
                d.vendor_id(),
                d.product_id(),
                d.interface_number(),
                d.usage_page(),
                d.usage(),
                d.product_string()
            );
        }
    }
    println!("-- receivers (FF00:0001) --");
    for d in api.device_list() {
        if d.vendor_id() != 0x046D || d.usage_page() != 0xFF00 || d.usage() != 1 {
            continue;
        }
        println!(
            "receiver {:04x}:{:04x} {:?}",
            d.vendor_id(),
            d.product_id(),
            d.product_string()
        );
        let dev = match api.open_path(d.path()) {
            Ok(v) => v,
            Err(e) => {
                println!("  open failed: {e}");
                continue;
            }
        };
        let ch = Arc::new(Channel::open(dev, 21, 21));
        for slot in 1..=6u8 {
            match probe_slot(&ch, slot) {
                Some(p) => {
                    println!(
                        "  slot {slot}: {} kind={:?} fw={:?} battery={:?}",
                        p.name, p.kind, p.firmware, p.battery
                    );
                    let s = Session::new(ch.clone(), slot);
                    if let Ok(map) = s.feature_map() {
                        for (id, idx) in &map {
                            println!("    feature {id:04X} @ index {idx}");
                        }
                    }
                    if let Ok(v) = s.fn_swap() {
                        println!("    fn_swap = {v}");
                    }
                    if let Ok(v) = s.pointer_speed() {
                        println!("    pointer_speed = {v}");
                    }
                }
                None => println!("  slot {slot}: (no response)"),
            }
        }
    }
}
