//! `usb/kb [-t] [-m] <ep_dir>`: user-space USB HID boot-protocol keyboard and
//! mouse (`-m`) driver, decoding 8-byte keyboard reports into Plan 9 `/dev/kbdin`
//! rune events and 3..4-byte mouse reports into `/dev/mousein`.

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

/// Translates USB HID navigation/function scancodes to Plan 9 PUA runes.
fn decode_hid_special(code: u8) -> Option<char> {
    Some(match code {
        0x49 => '\u{F014}', // Kins
        0x4a => '\u{F00D}', // Khome
        0x4b => '\u{F00F}', // Kpgup
        0x4d => '\u{F018}', // Kend
        0x4e => '\u{F013}', // Kpgdown
        0x4f => '\u{F012}', // Kright
        0x50 => '\u{F011}', // Kleft
        0x51 => '\u{F800}', // Kdown
        0x52 => '\u{F00E}', // Kup
        _ => return None,
    })
}

/// Decodes a 3- or 4-byte USB HID boot mouse report into a `#m/mousein` line.
fn decode_mouse_report(report: &[u8]) -> Option<alloc::string::String> {
    if report.len() < 3 {
        return None;
    }
    let raw_b = report[0];
    // USB HID boot mouse bits: 0=left(1), 1=right(4), 2=middle(2).
    let mut b = 0u32;
    if raw_b & 1 != 0 {
        b |= 1;
    }
    if raw_b & 4 != 0 {
        b |= 2;
    }
    if raw_b & 2 != 0 {
        b |= 4;
    }
    let dx = i32::from(report[1].cast_signed());
    let dy = i32::from(report[2].cast_signed());
    if report.len() >= 4 {
        let wheel = report[3].cast_signed();
        if wheel > 0 {
            b |= 8;
        } else if wheel < 0 {
            b |= 16;
        }
    }
    Some(format!("m {dx} {dy} {b}"))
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
    if decode_hid_special(0x52) != Some('\u{F00E}') {
        return Err("hid Kup failed");
    }
    if decode_mouse_report(&[0x03, 0x05, 0xfb]).as_deref() != Some("m 5 -5 5") {
        return Err("hid mouse decode failed");
    }
    Ok(())
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut ep_dir = None;
    let mut mouse_mode = false;
    for arg in args.iter().skip(1) {
        if arg == b"-t" {
            return self_test();
        }
        if arg == b"-m" {
            mouse_mode = true;
            continue;
        }
        ep_dir = core::str::from_utf8(arg).ok();
    }
    let Some(dir) = ep_dir else {
        r::eprintln!("usage: usb/kb [-t] [-m] <ep_dir>");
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

    if mouse_mode {
        let c_min = r::cstr(b"#m/mousein").map_err(|_| "bad mousein path")?;
        let min_fd = r::open(
            &c_min,
            OpenMode {
                access: Access::Write,
                flags: OpenFlags::empty(),
            },
        )
        .map_err(|_| "cannot open #m/mousein")?;
        let mut buf = [0u8; 8];
        loop {
            match r::read(ep_fd, &mut buf) {
                Ok(n) if n >= 3 => {
                    if let Some(msg) = decode_mouse_report(&buf[..n]) {
                        let _ = r::write(min_fd, msg.as_bytes());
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

    let c_kbdin = r::cstr(b"#c/kbdin").map_err(|_| "bad kbdin path")?;
    let kbdin_fd = r::open(
        &c_kbdin,
        OpenMode {
            access: Access::Write,
            flags: OpenFlags::empty(),
        },
    )
    .map_err(|_| "cannot open #c/kbdin")?;

    let mut prev = [0u8; 6];
    let mut buf = [0u8; 8];
    loop {
        match r::read(ep_fd, &mut buf) {
            Ok(n) if n >= 8 => {
                let bytes = decode_report(prev, buf);
                for &b in &bytes {
                    let ch = if b == b'\r' { b'\n' } else { b };
                    let _ = r::write(kbdin_fd, &[b'c', ch, 0]);
                }
                for &code in &buf[2..8] {
                    if code >= 4
                        && !prev.contains(&code)
                        && let Some(sp) = decode_hid_special(code)
                    {
                        let mut msg = [0u8; 8];
                        msg[0] = b'c';
                        let len = 1 + sp.encode_utf8(&mut msg[1..5]).len();
                        msg[len] = 0;
                        let _ = r::write(kbdin_fd, &msg[..=len]);
                    }
                }
                prev.copy_from_slice(&buf[2..8]);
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
