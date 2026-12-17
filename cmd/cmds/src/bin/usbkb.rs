//! `usb/kb [-t] <ep_dir>`: user-space USB HID boot-protocol keyboard driver,
//! decoding 8-byte HID reports into UTF-8 keystrokes written to `/dev/kbin`.

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

use alloc::format;
use alloc::vec::Vec;

use r::{Access, OpenFlags, OpenMode};

r::main!(run);

const MOD_CTRL: u8 = 0x11;
const MOD_SHIFT: u8 = 0x22;

/// Translates a USB HID Usage Page 0x07 scancode and modifier mask into a byte.
fn decode_hid_key(mods: u8, code: u8) -> Option<u8> {
    let shift = (mods & MOD_SHIFT) != 0;
    let ctrl = (mods & MOD_CTRL) != 0;
    if (0x04..=0x1d).contains(&code) {
        let base = code - 0x04;
        if ctrl {
            return Some(base + 1);
        }
        return Some(if shift { b'A' + base } else { b'a' + base });
    }
    let (plain, shifted) = match code {
        0x1e => (b'1', b'!'),
        0x1f => (b'2', b'@'),
        0x20 => (b'3', b'#'),
        0x21 => (b'4', b'$'),
        0x22 => (b'5', b'%'),
        0x23 => (b'6', b'^'),
        0x24 => (b'7', b'&'),
        0x25 => (b'8', b'*'),
        0x26 => (b'9', b'('),
        0x27 => (b'0', b')'),
        0x28 => (b'\r', b'\r'),
        0x29 => (0x1b, 0x1b),
        0x2a => (0x08, 0x08),
        0x2b => (b'\t', b'\t'),
        0x2c => (b' ', b' '),
        0x2d => (b'-', b'_'),
        0x2e => (b'=', b'+'),
        0x2f => (b'[', b'{'),
        0x30 => (b']', b'}'),
        0x31 => (b'\\', b'|'),
        0x33 => (b';', b':'),
        0x34 => (b'\'', b'"'),
        0x35 => (b'`', b'~'),
        0x36 => (b',', b'<'),
        0x37 => (b'.', b'>'),
        0x38 => (b'/', b'?'),
        0x4c => (0x7f, 0x7f),
        _ => return None,
    };
    Some(if shift { shifted } else { plain })
}

/// Decodes newly pressed keys from an 8-byte USB HID boot keyboard report
/// compared to the previous report's 6-key array.
fn decode_report(prev: [u8; 6], report: [u8; 8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mods = report[0];
    for &code in &report[2..8] {
        if code < 4 || prev.contains(&code) {
            continue;
        }
        if let Some(ch) = decode_hid_key(mods, code) {
            out.push(ch);
        }
    }
    out
}

fn self_test() -> Result<(), &'static str> {
    let mut prev = [0u8; 6];
    let r1 = [0x02, 0x00, 0x0b, 0x00, 0x00, 0x00, 0x00, 0x00]; // Shift + H
    if decode_report(prev, r1) != b"H" {
        return Err("hid Shift+H failed");
    }
    prev.copy_from_slice(&r1[2..8]);
    // Held key must not repeat spuriously.
    if !decode_report(prev, r1).is_empty() {
        return Err("hid repeat suppression failed");
    }
    let r2 = [0x00, 0x00, 0x0c, 0x28, 0x00, 0x00, 0x00, 0x00]; // i + Enter
    if decode_report(prev, r2) != b"i\r" {
        return Err("hid i+Enter failed");
    }
    Ok(())
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut ep_dir = None;
    for arg in args.iter().skip(1) {
        if arg == b"-t" {
            return self_test();
        }
        ep_dir = core::str::from_utf8(arg).ok();
    }
    let Some(dir) = ep_dir else {
        r::eprintln!("usage: usb/kb [-t] <ep_dir>");
        return Err("usage");
    };

    let data_path = format!("{dir}/data");
    let c_data = r::cstr(data_path.as_bytes()).map_err(|_| "bad ep path")?;
    let ep_fd = r::open(
        &c_data,
        OpenMode {
            access: Access::Read,
            flags: OpenFlags::empty(),
        },
    )
    .map_err(|_| "cannot open usb ep data")?;

    let c_kbin = r::cstr(b"#c/kbin").map_err(|_| "bad kbin path")?;
    let kbin_fd = r::open(
        &c_kbin,
        OpenMode {
            access: Access::Write,
            flags: OpenFlags::empty(),
        },
    )
    .map_err(|_| "cannot open #c/kbin")?;

    let mut prev = [0u8; 6];
    let mut buf = [0u8; 8];
    loop {
        match r::read(ep_fd, &mut buf) {
            Ok(n) if n >= 8 => {
                let bytes = decode_report(prev, buf);
                prev.copy_from_slice(&buf[2..8]);
                if !bytes.is_empty() {
                    let _ = r::write(kbin_fd, &bytes);
                }
            }
            Ok(_) => {
                let _ = r::sleep(10);
            }
            Err(_) => {
                let _ = r::sleep(20);
            }
        }
    }
}
